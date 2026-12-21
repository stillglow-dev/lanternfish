//! Part 2 of lane index-robust: truncated and bit-flipped files of every
//! on-disk kind a generation is made of. For each corruption the reader
//! (a pinned open, as a server does, then an exhaustive search of a query
//! sample and every nav lookup) must either refuse with an error, or
//! answer exactly as the clean generation does with `complete` set. It
//! must never panic, and never return a different answer marked complete.
//! A corrupt nav file reads as absent (nav unavailable, honest), never as
//! other records.
//!
//! Already covered elsewhere, not repeated here: one flipped byte at a few
//! offsets of `lanternfish.idx` (`fixtures.rs`
//! `corruption_and_manifest_mismatch_are_detected`, and the sparse
//! variant), whole-file content CRC by `verify_content` (same test), a
//! flipped manifest copy and `overlay.json` (`manifest_copy.rs`,
//! `lanternfish-server` `generations.rs`), the nav file's own checks
//! (`nav.rs` `a_nav_read_error_fails_the_open_and_publishes_nothing`).
//! This file adds truncation of every kind, every byte of the small files,
//! and offsets across the large ones, all through the serving path.
//!
//! `content.bin` flips (lane index-robust D1, fixed): every read of a
//! doc's content checks its per-document sum (format 7/8), so a flipped
//! document byte is a `ContentCorrupt` error (the query fails closed),
//! never a different answer marked complete. The sum table itself lives
//! in `lanternfish.idx`, whose section CRC refuses a flip in it at open
//! (`a_flip_in_the_sum_table_is_refused_at_open`).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use common::{query, ref_at, repo_entry, tree_commit};
use lanternfish_core::{Engine, HitKey, Manifest, Query, SearchOpts};
use lanternfish_index::format::{CONTENT_FILE, Header, INDEX_FILE, SectionKind, has_doc_sums};
use lanternfish_index::nav::{NAV_FILE, NavBuild, NavLookup, NavView, generation_pairs};
use lanternfish_index::reader::ContentCorrupt;
use lanternfish_index::snapshot::{CURRENT_FILE, OVERLAY_FILE, read_record};
use lanternfish_index::{Snapshot, SpikeEngine};

const GO_A: &[u8] = b"package a\n\n// Alpha is documented.\nfunc Alpha() int { return 1 }\n";
const RS_LIB: &[u8] = b"/// Lib.\npub fn beta() -> u32 { 2 }\npub struct Gamma;\n";
const RS_LIB2: &[u8] = b"pub fn beta() -> u32 { 3 }\npub const THETA: u32 = 9;\n";
const PY_B: &[u8] = b"class Epsilon:\n    zeta = 1\n\ndef eta():\n    return 'eta'\n";
const TXT: &[u8] = b"plain words: needle_one and needle_two, no grammar\n";
const TXT2: &[u8] = b"more words: needle_two again, needle_three new\n";

type Answers = Vec<Vec<(HitKey, Option<String>)>>;

/// Everything a reader returns that must not change silently.
#[derive(Debug, PartialEq)]
struct Observed {
    generation: u64,
    fingerprint: String,
    answers: Answers,
    nav: BTreeMap<String, NavLookup>,
    nav_available: bool,
}

fn manifests(mirror: &Path) -> (Manifest, Manifest) {
    let a = tree_commit(
        mirror,
        "refs/heads/main",
        &[("src/lib.rs", RS_LIB), ("a.go", GO_A), ("notes.txt", TXT)],
    );
    let b = tree_commit(
        mirror,
        "refs/heads/next",
        &[
            ("src/lib.rs", RS_LIB2),
            ("a.go", GO_A),
            ("b.py", PY_B),
            ("notes.txt", TXT),
            ("more.txt", TXT2),
        ],
    );
    let mk = |refs| {
        let mut m = Manifest {
            format_version: 1,
            tier: "corrupt".into(),
            repos: vec![repo_entry("x/one", mirror, refs)],
        };
        m.sort();
        m
    };
    (
        mk(vec![ref_at("refs/heads/main", &a)]),
        mk(vec![
            ref_at("refs/heads/main", &a),
            ref_at("refs/heads/next", &b),
        ]),
    )
}

fn queries() -> Vec<Query> {
    [
        ("needle_two", false, true),
        ("needle_(one|three)", true, true),
        ("beta", false, false),
        ("^pub ", true, true),
        ("e", false, true),
    ]
    .iter()
    .enumerate()
    .map(|(i, (p, re, cs))| query(&format!("C{i}"), p, *re, *cs, None))
    .collect()
}

/// Open as a server does and read everything; `Err` for a refusal.
fn observe(dir: &Path, qs: &[Query]) -> anyhow::Result<Observed> {
    let s = Snapshot::open_pinned(dir)?;
    let mut answers = Vec::new();
    for q in qs {
        let r = s.search(q, &SearchOpts::exhaustive())?;
        anyhow::ensure!(r.complete, "an incomplete answer is honest, not a match");
        let mut v: Vec<(HitKey, Option<String>)> =
            r.hits.into_iter().map(|h| (h.key(), h.line_text)).collect();
        v.sort();
        answers.push(v);
    }
    let g = s.as_generation();
    let view = NavView::open(g, NavBuild::in_process().scheme())?;
    let mut nav = BTreeMap::new();
    for (d, gr) in generation_pairs(g)? {
        nav.insert(format!("{d}:{gr:?}"), view.lookup(d, gr));
    }
    Ok(Observed {
        generation: s.generation(),
        fingerprint: s.manifest_fingerprint().to_owned(),
        answers,
        nav,
        nav_available: view.available(),
    })
}

/// A served generation with every file kind: a base in a segment (after a
/// compaction) or in place, an overlay with docs, nav files on both.
struct Fx {
    _tmp: tempfile::TempDir,
    clean: PathBuf,
    qs: Vec<Query>,
    want: Observed,
}

fn fixture(compacted_base: bool) -> Fx {
    fixture_with(compacted_base, false)
}

/// With `sparse`, the sparse-gram scheme (index format 8).
fn fixture_with(compacted_base: bool, sparse: bool) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = manifests(&tmp.path().join("m.git"));
    let clean = tmp.path().join("clean");
    std::fs::create_dir_all(&clean).unwrap();
    let e = if sparse {
        SpikeEngine::with_scheme(
            lanternfish_index::scheme::AnyScheme::Sparse(
                lanternfish_index::sparse::SparseScheme::default_trained(8).unwrap(),
            ),
            lanternfish_core::SkipRules::LEGACY_D2,
        )
    } else {
        SpikeEngine::legacy_d2()
    };
    let mut e = e.with_nav(NavBuild::in_process());
    e.index(&a, &clean).unwrap();
    if compacted_base {
        // Move the base into `segments/` (compact needs the current manifest).
        e.compact(&a, &clean).unwrap();
    }
    e.update(&b, &clean).unwrap();
    let rec = read_record(&clean).unwrap().unwrap();
    let ov = rec.overlay.as_ref().expect("an overlay");
    assert!(ov.docs > 0, "the overlay has docs");
    let qs = queries();
    let want = observe(&clean, &qs).unwrap();
    assert!(want.nav_available, "nav on both segments");
    assert!(!want.nav.is_empty());
    assert!(
        want.answers.iter().all(|a| !a.is_empty()),
        "every query matches"
    );
    Fx {
        _tmp: tmp,
        clean,
        qs,
        want,
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &p);
        } else {
            std::fs::copy(e.path(), &p).unwrap();
        }
    }
}

/// The files of the clean generation, by kind.
fn kinds(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    let rec = read_record(dir).unwrap().unwrap();
    let base = dir.join(&rec.base.dir);
    let ov = dir.join(&rec.overlay.as_ref().unwrap().dir);
    vec![
        ("CURRENT", dir.join(CURRENT_FILE)),
        (
            "manifest copy",
            dir.join(&rec.manifest.as_ref().unwrap().path),
        ),
        ("overlay.json", ov.join(OVERLAY_FILE)),
        ("base lanternfish.idx", base.join(INDEX_FILE)),
        ("base content.bin", base.join(CONTENT_FILE)),
        ("base nav.lfnav", base.join(NAV_FILE)),
        ("overlay lanternfish.idx", ov.join(INDEX_FILE)),
        ("overlay content.bin", ov.join(CONTENT_FILE)),
        ("overlay nav.lfnav", ov.join(NAV_FILE)),
    ]
}

#[derive(Debug, Default)]
struct Tally {
    refused: u64,
    same: u64,
    nav_dropped: u64,
    /// Refusals that carry the typed [`ContentCorrupt`] error.
    corrupt_content: u64,
    wrong: Vec<String>,
}

/// Apply `damage` to `file` (relative to the clean dir) in a scratch copy
/// and classify what the reader does.
fn try_one(
    fx: &Fx,
    scratch: &Path,
    rel: &Path,
    damage: &dyn Fn(&mut Vec<u8>),
    what: &str,
    t: &mut Tally,
) {
    let _ = std::fs::remove_dir_all(scratch);
    copy_dir(&fx.clean, scratch);
    let p = scratch.join(rel);
    let mut bytes = std::fs::read(&p).unwrap();
    damage(&mut bytes);
    std::fs::write(&p, &bytes).unwrap();
    let r = catch_unwind(AssertUnwindSafe(|| observe(scratch, &fx.qs)));
    match r {
        Err(_) => t.wrong.push(format!("{what}: PANIC")),
        Ok(Err(e)) => {
            t.refused += 1;
            if e.chain().any(|c| c.downcast_ref::<ContentCorrupt>().is_some()) {
                t.corrupt_content += 1;
            }
        }
        // (In `lanternfish.idx` these are the alignment padding bytes
        // between sections, which no reader uses: runs ending at 8-byte
        // boundaries.)
        Ok(Ok(o)) if o == fx.want => t.same += 1,
        // A corrupt nav file reads as absent: the generation is served
        // nav-unavailable, every lookup says so, answers are unchanged.
        Ok(Ok(o))
            if !o.nav_available
                && o.answers == fx.want.answers
                && o.generation == fx.want.generation
                && o.fingerprint == fx.want.fingerprint
                && o.nav.values().all(|l| *l == NavLookup::Unavailable) =>
        {
            t.nav_dropped += 1
        }
        Ok(Ok(o)) => t.wrong.push(format!(
            "{what}: a different answer marked complete (generation {} vs {}, answers equal: {}, nav \
             available: {})",
            o.generation,
            fx.want.generation,
            o.answers == fx.want.answers,
            o.nav_available
        )),
    }
}

fn offsets(len: usize, every_byte_up_to: usize) -> Vec<usize> {
    if len <= every_byte_up_to {
        return (0..len).collect();
    }
    // The first 512 bytes (headers, section tables) byte by byte, then
    // about 400 more spread over the rest.
    let mut v: Vec<usize> = (0..512.min(len)).collect();
    let step = ((len - 512) / 400).max(1);
    v.extend((512..len).step_by(step));
    v.push(len - 1);
    v.dedup();
    v
}

/// Truncations of every kind; with `flips`, bit flips too (`content.bin`
/// only with `content_flips`).
fn run(fx: &Fx, flips: bool, content_flips: bool, only: &[&str]) -> BTreeMap<&'static str, Tally> {
    let scratch = fx._tmp.path().join("scratch");
    let mut out = BTreeMap::new();
    for (kind, path) in kinds(&fx.clean) {
        if !only.is_empty() && !only.contains(&kind) {
            continue;
        }
        let rel = path.strip_prefix(&fx.clean).unwrap().to_owned();
        let len = std::fs::metadata(&path).unwrap().len() as usize;
        let mut t = Tally::default();
        for cut in [0, 1, len / 2, len.saturating_sub(1)] {
            try_one(
                fx,
                &scratch,
                &rel,
                &|b| b.truncate(cut),
                &format!("{kind} truncated to {cut} of {len}"),
                &mut t,
            );
        }
        let is_content = kind.ends_with("content.bin");
        if (flips || kind == "CURRENT") && (!is_content || content_flips) {
            for at in offsets(len, 8192) {
                for mask in [0x01u8, 0x80] {
                    try_one(
                        fx,
                        &scratch,
                        &rel,
                        &|b| b[at] ^= mask,
                        &format!("{kind} byte {at} ^ {mask:#04x}"),
                        &mut t,
                    );
                }
            }
        }
        eprintln!(
            "{kind} ({len} bytes): refused {}, identical {}, nav dropped {}, wrong {}",
            t.refused,
            t.same,
            t.nav_dropped,
            t.wrong.len()
        );
        out.insert(kind, t);
    }
    out
}

/// Every file kind of a generation, in [`kinds`]' order. The tests below
/// are split by kind so they can run in parallel; `every_kind_has_its_tests`
/// keeps this list equal to what [`kinds`] returns.
const KINDS: [&str; 9] = [
    "CURRENT",
    "manifest copy",
    "overlay.json",
    "base lanternfish.idx",
    "base content.bin",
    "base nav.lfnav",
    "overlay lanternfish.idx",
    "overlay content.bin",
    "overlay nav.lfnav",
];

/// True when `v` holds each of `0..v.len()` exactly once: a split names
/// every part once.
const fn is_permutation(v: &[usize]) -> bool {
    let mut i = 0;
    while i < v.len() {
        if v[i] >= v.len() {
            return false;
        }
        let mut j = i + 1;
        while j < v.len() {
            if v[i] == v[j] {
                return false;
            }
            j += 1;
        }
        i += 1;
    }
    true
}

/// One `#[test]` per listed index into `$list`, each calling `$f` with
/// that entry; the indices must be exactly `0..$list.len()`, checked at
/// compile time, so no entry can be left without its test.
macro_rules! split_tests {
    ($list:ident, $f:expr; $($name:ident = $i:literal),+ $(,)?) => {
        const _: () = assert!(
            [$($i),+].len() == $list.len() && is_permutation(&[$($i),+]),
            "every entry needs exactly one test"
        );
        $(
            #[test]
            fn $name() {
                ($f)($list[$i]);
            }
        )+
    };
}

#[test]
fn every_kind_has_its_tests() {
    let fx = fixture(true);
    let names: Vec<&str> = kinds(&fx.clean).into_iter().map(|(k, _)| k).collect();
    assert_eq!(names, KINDS);
}

/// The checks of `corrupt_files_are_refused_or_harmless` on the tallies of
/// whichever kinds were run.
fn assert_refused_or_harmless(compacted: bool, tallies: &BTreeMap<&'static str, Tally>) {
    let wrong: Vec<&String> = tallies.values().flat_map(|t| &t.wrong).collect();
    assert!(
        wrong.is_empty(),
        "base compacted={compacted}: {} wrong outcomes, first: {:?}",
        wrong.len(),
        wrong.iter().take(5).collect::<Vec<_>>()
    );
    // The checks that make this hold, per kind: BLAKE3 in CURRENT
    // refuses every change to the copy and the overlay table; the
    // index's CRCs refuse every flip that matters (the identical ones
    // land in alignment padding no reader uses).
    for (k, t) in tallies {
        match *k {
            "manifest copy" | "overlay.json" => {
                assert_eq!(t.same, 0, "{k}: every change must be refused")
            }
            "base lanternfish.idx" | "overlay lanternfish.idx" => {
                assert!(t.refused > 0, "{k}")
            }
            "CURRENT" => assert_eq!(t.wrong.len(), 0),
            "base nav.lfnav" | "overlay nav.lfnav" => {
                assert_eq!(t.refused, 0, "{k}: a corrupt nav file reads as absent")
            }
            _ => {}
        }
    }
}

/// Every kind but `content.bin` flips: refused or identical, never a
/// different complete answer, never a panic. The base in a segment, with
/// every flip, one test per file kind.
fn corrupt_files_are_refused_or_harmless(kind: &str) {
    let fx = fixture(true);
    let tallies = run(&fx, true, false, &[kind]);
    assert_eq!(tallies.keys().copied().collect::<Vec<_>>(), [kind]);
    assert_refused_or_harmless(true, &tallies);
}

split_tests! { KINDS, corrupt_files_are_refused_or_harmless;
    corrupt_current_is_refused_or_harmless = 0,
    corrupt_manifest_copy_is_refused_or_harmless = 1,
    corrupt_overlay_json_is_refused_or_harmless = 2,
    corrupt_base_idx_is_refused_or_harmless = 3,
    corrupt_base_content_is_refused_or_harmless = 4,
    corrupt_base_nav_is_refused_or_harmless = 5,
    corrupt_overlay_idx_is_refused_or_harmless = 6,
    corrupt_overlay_content_is_refused_or_harmless = 7,
    corrupt_overlay_nav_is_refused_or_harmless = 8,
}

/// The base in place: truncations of every kind and CURRENT's flips (the
/// same file kinds as in a segment, whose tests flip every byte).
#[test]
fn corrupt_files_in_place_are_refused_or_harmless() {
    let fx = fixture(false);
    let tallies = run(&fx, false, false, &[]);
    assert_eq!(
        tallies.keys().copied().collect::<BTreeSet<_>>(),
        KINDS.into()
    );
    assert_refused_or_harmless(false, &tallies);
}

/// D1 (fixed by per-document checksums, format 7/8): a flipped byte in
/// `content.bin` (a document's bytes) used to change answers still marked
/// complete. Every such flip is now refused with the typed
/// `ContentCorrupt` error when the document is read.
///
/// The base in a segment (written by a compaction) and in place (by
/// `index`), each with an overlay (written by `update`). Review LOW b: and
/// the sparse scheme (format 8), with every byte of its sum tables too
/// (`a_flip_in_the_sparse_sum_table_is_refused_at_open`). One test per
/// fixture and content file.
fn content_flip_is_never_a_complete_wrong_answer(compacted: bool, sparse: bool, kind: &str) {
    let fx = fixture_with(compacted, sparse);
    let tallies = run(&fx, true, true, &[kind]);
    assert_eq!(tallies.keys().copied().collect::<Vec<_>>(), [kind]);
    let wrong: Vec<&String> = tallies.values().flat_map(|t| &t.wrong).collect();
    assert!(
        wrong.is_empty(),
        "compacted={compacted} sparse={sparse}: {} wrong complete answers, first: {:?}",
        wrong.len(),
        wrong.iter().take(5).collect::<Vec<_>>()
    );
    let t = &tallies[kind];
    assert!(t.corrupt_content > 0, "{kind}: {t:?}");
    // Every refusal of a flip is the typed error (the 4 truncations
    // are refused at open, by the content length).
    assert_eq!(t.corrupt_content + 4, t.refused, "{kind}: {t:?}");
}

/// The content files of a generation, for the content flip tests.
const CONTENT_KINDS: [&str; 2] = ["base content.bin", "overlay content.bin"];

#[test]
fn content_kinds_are_kinds() {
    assert!(CONTENT_KINDS.iter().all(|k| KINDS.contains(k)));
}

split_tests! { CONTENT_KINDS, |k| content_flip_is_never_a_complete_wrong_answer(true, false, k);
    content_flip_compacted_base_is_never_a_complete_wrong_answer = 0,
    content_flip_compacted_overlay_is_never_a_complete_wrong_answer = 1,
}

split_tests! { CONTENT_KINDS, |k| content_flip_is_never_a_complete_wrong_answer(false, false, k);
    content_flip_in_place_base_is_never_a_complete_wrong_answer = 0,
    content_flip_in_place_overlay_is_never_a_complete_wrong_answer = 1,
}

split_tests! { CONTENT_KINDS, |k| content_flip_is_never_a_complete_wrong_answer(true, true, k);
    content_flip_sparse_base_is_never_a_complete_wrong_answer = 0,
    content_flip_sparse_overlay_is_never_a_complete_wrong_answer = 1,
}

/// The sparse scheme (format 8): every byte of its sum tables flipped.
#[test]
fn a_flip_in_the_sparse_sum_table_is_refused_at_open() {
    let fx = fixture_with(true, true);
    let rec = read_record(&fx.clean).unwrap().unwrap();
    let base = lanternfish_index::Index::open(&fx.clean.join(&rec.base.dir), None).unwrap();
    assert_eq!(
        base.format_version(),
        lanternfish_index::format::FORMAT_VERSION_V2
    );
    sum_table_flips_are_refused(&fx);
}

/// Every byte of the per-document sum table, in the base and the overlay,
/// flipped: the idx section CRC refuses the segment at open.
#[test]
fn a_flip_in_the_sum_table_is_refused_at_open() {
    sum_table_flips_are_refused(&fixture(true));
}

fn sum_table_flips_are_refused(fx: &Fx) {
    let scratch = fx._tmp.path().join("sums");
    let rec = read_record(&fx.clean).unwrap().unwrap();
    for seg in [
        rec.base.dir.clone(),
        rec.overlay.as_ref().unwrap().dir.clone(),
    ] {
        let rel = Path::new(&seg).join(INDEX_FILE);
        let bytes = std::fs::read(fx.clean.join(&rel)).unwrap();
        let h = Header::decode(&bytes).unwrap();
        assert!(has_doc_sums(h.format_version));
        let s = h.section(SectionKind::DocSums).unwrap();
        assert!(s.len > 0);
        let mut t = Tally::default();
        for at in s.offset as usize..(s.offset + s.len) as usize {
            try_one(
                fx,
                &scratch,
                &rel,
                &|b| b[at] ^= 0x01,
                &format!("{seg} sum byte {at}"),
                &mut t,
            );
        }
        assert_eq!(t.refused, s.len, "{seg}: {t:?}");
    }
}

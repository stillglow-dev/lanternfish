//! Determinism (docs/design/nav.md §9.1) and the seeded mutation test
//! (§9.2).
//!
//! - Every golden file parsed three times in-process and three times
//!   through the worker gives byte-identical records and identical parse
//!   callback counts (design F15: tree-sitter calls back once per 100 parse
//!   operations, a function of the input and the library version).
//! - Seeded mutations of the golden files (splice, duplicate, truncate,
//!   byte flips, random insertions) through the worker: the worker always
//!   answers and every record validates. Run through the worker only: a
//!   grammar's external scanner can loop without a progress callback (F16
//!   is false), which only the worker's backstop stops. The `--ignored`
//!   variant runs many more iterations.

use std::path::{Path, PathBuf};
use std::time::Duration;

use lanternfish_nav::{
    Grammar, NavLimits, ParseBackend, ParseItem, WorkerCommand, WorkerConfig, grammar_of, parse_all,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

fn worker(workers: usize) -> ParseBackend {
    let mut c = WorkerConfig::new(WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_lanternfish-nav-worker")),
        args: Vec::new(),
    });
    c.workers = workers;
    c.backstop = Duration::from_secs(30);
    c.test_hook = None;
    ParseBackend::Worker(c)
}

fn goldens() -> Vec<(Grammar, PathBuf, Vec<u8>)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut v = Vec::new();
    for g in Grammar::ALL {
        let mut files: Vec<PathBuf> = std::fs::read_dir(root.join(g.name()))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| grammar_of(&p.to_string_lossy()).is_some())
            .collect();
        files.sort();
        for f in files {
            let c = std::fs::read(&f).unwrap();
            v.push((g, f, c));
        }
    }
    v
}

#[test]
fn in_process_and_worker_records_are_identical() {
    // Each golden file, and each repeated 80 times (tens of KiB, hundreds
    // of callbacks), so the callback counts are not trivially small.
    let mut files = goldens();
    let big: Vec<_> = files
        .iter()
        .map(|(g, f, c)| {
            (
                *g,
                f.with_extension(format!("x80.{}", f.extension().unwrap().to_string_lossy())),
                c.repeat(80),
            )
        })
        .collect();
    files.extend(big);
    let items: Vec<ParseItem<'_>> = files
        .iter()
        .map(|(g, _, c)| ParseItem {
            grammar: *g,
            content: c,
        })
        .collect();
    let limits = NavLimits::default();
    let mut runs = Vec::new();
    for _ in 0..3 {
        runs.push(parse_all(&ParseBackend::InProcess, &limits, &items).unwrap());
    }
    for workers in [1, 3, 2] {
        runs.push(parse_all(&worker(workers), &limits, &items).unwrap());
    }
    let first = &runs[0];
    for (i, r) in runs.iter().enumerate() {
        let enc: Vec<Vec<u8>> = r.records.iter().map(|x| x.encode()).collect();
        let want: Vec<Vec<u8>> = first.records.iter().map(|x| x.encode()).collect();
        assert_eq!(enc, want, "run {i}: records differ");
        assert_eq!(
            r.parse_callbacks, first.parse_callbacks,
            "run {i}: callback counts differ"
        );
    }
    for ((g, f, c), cb) in files.iter().zip(&first.parse_callbacks) {
        eprintln!(
            "callbacks {cb:4} {g:10} {} ({} bytes)",
            f.file_name().unwrap().to_string_lossy(),
            c.len()
        );
    }
}

fn mutate(rng: &mut ChaCha8Rng, base: &[u8], donor: &[u8]) -> Vec<u8> {
    let mut v = base.to_vec();
    let rounds = rng.random_range(1..=4);
    for _ in 0..rounds {
        if v.is_empty() {
            v.extend_from_slice(donor);
        }
        let n = v.len();
        match rng.random_range(0..6) {
            0 => {
                // splice a slice of the donor in
                let a = rng.random_range(0..donor.len());
                let b = rng.random_range(a..=donor.len());
                let at = rng.random_range(0..=n);
                v.splice(at..at, donor[a..b].iter().copied());
            }
            1 => {
                // duplicate a range
                let a = rng.random_range(0..n);
                let b = rng.random_range(a..=n.min(a + 512));
                let copy = v[a..b].to_vec();
                let times = rng.random_range(1..=16);
                for _ in 0..times {
                    v.splice(b..b, copy.iter().copied());
                }
            }
            2 => {
                let at = rng.random_range(0..=n);
                v.truncate(at);
            }
            3 => {
                for _ in 0..rng.random_range(1..=8) {
                    let i = rng.random_range(0..n);
                    v[i] ^= 1 << rng.random_range(0..8);
                }
            }
            4 => {
                let at = rng.random_range(0..=n);
                let junk: Vec<u8> = (0..rng.random_range(1..=64))
                    .map(|_| rng.random())
                    .collect();
                v.splice(at..at, junk);
            }
            _ => {
                // delimiter storm: brackets, quotes and comment openers
                let at = rng.random_range(0..=n);
                let set = b"(){}[]\"'`/*#<>;\\\n";
                let junk: Vec<u8> = (0..rng.random_range(1..=256))
                    .map(|_| set[rng.random_range(0..set.len())])
                    .collect();
                v.splice(at..at, junk);
            }
        }
    }
    v
}

fn mutation_run(per_file: usize, seed: u64) {
    let files = goldens();
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut cases: Vec<(Grammar, Vec<u8>)> = Vec::new();
    for (g, _, c) in &files {
        for _ in 0..per_file {
            let donor = &files[rng.random_range(0..files.len())].2;
            cases.push((*g, mutate(&mut rng, c, donor)));
        }
    }
    let items: Vec<ParseItem<'_>> = cases
        .iter()
        .map(|(g, c)| ParseItem {
            grammar: *g,
            content: c,
        })
        .collect();
    let out = parse_all(&worker(2), &NavLimits::default(), &items).expect("pool never fails");
    assert_eq!(out.records.len(), cases.len());
    for ((_, c), r) in cases.iter().zip(&out.records) {
        r.validate(c.len() as u64).unwrap();
    }
    eprintln!(
        "mutations {} seed {seed}: {:?}, spawns {}",
        cases.len(),
        out.stats.by_status,
        out.stats.worker_spawns
    );
}

#[test]
fn seeded_mutations_through_the_worker() {
    mutation_run(12, 0x6c61_6e74_6e61_7631);
}

#[test]
#[ignore = "long mutation run; `cargo test -p lanternfish-nav -- --ignored`"]
fn seeded_mutations_long() {
    let seed = std::env::var("LANTERNFISH_NAV_MUTATION_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    mutation_run(400, seed);
}

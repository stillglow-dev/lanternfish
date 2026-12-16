//! Seeded generators shared by the `fuzz_*` tests (no new dependencies:
//! `rand` and `rand_chacha` are already here).
//!
//! `LANTERNFISH_FUZZ_CASES` sets the case count per property (default
//! 100000); `LANTERNFISH_FUZZ_SEED` sets the seed. A failure message always
//! carries the seed and case index, so a failing case replays exactly.

#![allow(dead_code)]

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

pub type Rand = ChaCha8Rng;

pub fn cases() -> usize {
    std::env::var("LANTERNFISH_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000)
}

pub fn seed() -> u64 {
    std::env::var("LANTERNFISH_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x1a27_e2f1_5400_0001)
}

/// Run `f(rng, case)` for every case. Each case has its own RNG stream so a
/// failing `(seed, case)` pair replays alone.
pub fn run(name: &str, f: impl FnMut(&mut Rand, usize)) {
    run_div(name, 1, f);
}

/// As [`run`] with `cases() / div` cases, for properties that compile many
/// regexes per case (the divisor keeps the whole suite near a minute).
pub fn run_div(name: &str, div: usize, mut f: impl FnMut(&mut Rand, usize)) {
    let seed = seed();
    for i in 0..cases() / div {
        let mut rng = Rand::seed_from_u64(seed ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut rng, i)));
        if let Err(e) = r {
            eprintln!("FUZZ FAILURE in {name}: seed={seed} case={i}");
            std::panic::resume_unwind(e);
        }
    }
}

/// Fragments an adversarial path, ref or glob is built from.
const FRAGS: &[&str] = &[
    "a",
    "b",
    "c",
    "Z",
    "0",
    "x.y",
    "foo",
    "bar",
    "dir",
    "-",
    "_",
    ".",
    "..",
    "...",
    "/",
    "//",
    "/",
    "/",
    "./",
    "../",
    "\\",
    "\0",
    "\n",
    "\t",
    "\u{7f}",
    "\u{1f}",
    "%2e",
    "%2e%2e",
    "%2f",
    "%5c",
    "%00",
    "\u{e9}",
    "e\u{301}",
    "\u{ff0f}",
    "\u{ff0e}",
    "\u{200b}",
    "\u{202e}",
    "\u{85}",
    "\u{feff}",
    "\u{1f600}",
    " ",
    "~",
    "^",
    ":",
    "?",
    "*",
    "**",
    "[",
    "]",
    "{",
    "}",
    ",",
    "!",
    "@",
    "@{",
    "refs/",
    "refs/heads/",
    "refs/tags/",
    "heads/",
    "tags/",
    "HEAD",
    "@",
    ".lock",
    "a.lock",
    "-x",
    "[ab]",
    "[!a]",
    "[a-c]",
    "{a,b}",
    "*.rs",
    "?",
    "**/",
    "/**",
];

pub fn adversarial(rng: &mut Rand) -> String {
    let mut s = String::new();
    match rng.random_range(0..40) {
        0 => return String::new(),
        1 => return "a/".repeat(rng.random_range(500..3000)),
        2 => return "x".repeat(rng.random_range(250..5000)),
        3 => return "{".repeat(rng.random_range(1..1100)),
        4 => return "*".repeat(rng.random_range(1..1100)),
        5 => return "{a,".repeat(rng.random_range(1..400)) + &"}".repeat(rng.random_range(0..400)),
        6 => return "[".repeat(rng.random_range(1..1100)),
        _ => {}
    }
    for _ in 0..rng.random_range(1..12) {
        s.push_str(FRAGS[rng.random_range(0..FRAGS.len())]);
    }
    s
}

/// Mutate: insert, delete, swap or duplicate a char or fragment.
pub fn mutate(rng: &mut Rand, s: &str) -> String {
    let mut cs: Vec<char> = s.chars().collect();
    for _ in 0..rng.random_range(1..4) {
        match rng.random_range(0..4) {
            0 => {
                let at = rng.random_range(0..=cs.len());
                for (k, c) in FRAGS[rng.random_range(0..FRAGS.len())].chars().enumerate() {
                    cs.insert(at + k, c);
                }
            }
            1 if !cs.is_empty() => {
                cs.remove(rng.random_range(0..cs.len()));
            }
            2 if cs.len() >= 2 => {
                let (a, b) = (rng.random_range(0..cs.len()), rng.random_range(0..cs.len()));
                cs.swap(a, b);
            }
            3 if !cs.is_empty() => {
                let a = rng.random_range(0..cs.len());
                let c = cs[a];
                cs.insert(a, c);
            }
            _ => {}
        }
    }
    cs.into_iter().collect()
}

/// A well-formed (canonical) path built from safe-ish segments, sometimes
/// with odd Unicode.
pub fn valid_path(rng: &mut Rand) -> String {
    const SEG: &[&str] = &[
        "a", "b", "ab", "src", "x.y", ".hidden", "..x", "x..", "%2e%2e", "\u{e9}", "e\u{301}",
        "\u{ff0f}", "\u{202e}", "a b", "-", "_", "0",
    ];
    let n = rng.random_range(1..5);
    (0..n)
        .map(|_| SEG[rng.random_range(0..SEG.len())])
        .collect::<Vec<_>>()
        .join("/")
}

/// Either an adversarial string, a mutated valid one, or a valid one.
pub fn input(rng: &mut Rand) -> String {
    match rng.random_range(0..4) {
        0 => adversarial(rng),
        1 => valid_path(rng),
        _ => {
            let v = valid_path(rng);
            mutate(rng, &v)
        }
    }
}

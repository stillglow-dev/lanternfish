//! The client's copy of the server's repository-id rule (R99, design
//! `rg-client.md` §4.1a): leg B never sends a candidate the server would
//! refuse, because one `invalid_repo` fails the whole request. Both
//! directions over a fuzzed corpus, so a drift fails here, at build time.

use lanternfish_client::{MAX_REPO_LEN, repo_id_ok};
use lanternfish_server::canon;

/// Pieces that exercise every rule: separators, dot segments, backslash,
/// C0, DEL, C1, Unicode whitespace (`char::is_whitespace` is not
/// ASCII-only), and multibyte characters.
const PIECES: &[&str] = &[
    "a", "b", "acme", "/", "/", ".", "..", "\\", " ", "\t", "\n", "\0", "\x1f", "\x7f", "\u{85}",
    "\u{a0}", "\u{2028}", "\u{3000}", "\u{200b}", "é", "日本", "-", "_", "x.y", "@",
];

/// A fixed xorshift, so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn agree(s: &str) {
    assert_eq!(
        repo_id_ok(s),
        canon::repo_id(s).is_ok(),
        "the client and the server disagree on {s:?}"
    );
}

#[test]
fn the_mirror_agrees_with_the_server_rule() {
    assert_eq!(MAX_REPO_LEN, canon::MAX_REPO_LEN);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut ok, mut bad) = (0, 0);
    for _ in 0..200_000 {
        let n = rng.below(10);
        let s: String = (0..n).map(|_| PIECES[rng.below(PIECES.len())]).collect();
        agree(&s);
        if repo_id_ok(&s) {
            ok += 1;
        } else {
            bad += 1;
        }
    }
    // Both sides of the rule are exercised.
    assert!(ok > 10_000 && bad > 10_000, "{ok} accepted, {bad} refused");
    // The length limit, in bytes, with a multibyte character across it.
    for (stem, tail) in [
        (1024, ""),
        (1025, ""),
        (1022, "é"),
        (1023, "é"),
        (1021, "日"),
    ] {
        let s = format!("{}{tail}", "a".repeat(stem));
        agree(&s);
        agree(&format!("o/{}", &s[2..]));
    }
    // Every byte value as a one-character id, and inside one.
    for c in (0u32..0x3100).filter_map(char::from_u32) {
        agree(&c.to_string());
        agree(&format!("owner/na{c}me"));
    }
}

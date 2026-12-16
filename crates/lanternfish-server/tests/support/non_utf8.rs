//! R107: the fixtures' one file at a non-UTF-8 path, `bad-\xff.txt` on
//! `fixtures/edge@refs/heads/main` (`fixtures/make_fixtures.sh`), holds
//! one line. A search whose repo filter admits edge and whose pattern
//! matches that line answers `complete: false` with exactly one
//! `non_utf8_path` entry (design p5-server, "Files at non-UTF-8 paths").

#![allow(dead_code)]

use serde_json::Value;

pub const REPO: &str = "fixtures/edge";
pub const REF: &str = "refs/heads/main";
/// The file's one line.
pub const LINE: &str = "NON_UTF8_PATH_MARKER";
/// A zoekt-syntax term without [`REPO`]: rescopes a test that collides
/// with the file only through a broad pattern.
pub const NOT_EDGE: &str = "-repo:^fixtures/edge$";

/// Whether a pattern matches [`LINE`]: an oracle apart from the engine
/// (the `regex` crate on the literal line).
pub fn hit(pattern: &str, is_regex: bool, case_sensitive: bool) -> bool {
    let p = if is_regex {
        pattern.to_string()
    } else {
        regex::escape(pattern)
    };
    regex::RegexBuilder::new(&p)
        .case_insensitive(!case_sensitive)
        .build()
        .is_ok_and(|r| r.is_match(LINE))
}

/// The `non_utf8_path` entries a search over edge's main must report.
pub fn want(hit: bool) -> Vec<(String, String, u64)> {
    if hit {
        vec![(REPO.to_string(), REF.to_string(), 1)]
    } else {
        Vec::new()
    }
}

/// `(repo, ref, count)` of every `non_utf8_path` entry of a `skipped`
/// list (a search_code envelope's or `Lanternfish.skipped`).
pub fn entries(skipped: &Value) -> Vec<(String, String, u64)> {
    skipped
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|s| s["reason"] == "non_utf8_path")
                .map(|s| {
                    (
                        s["scope"]["repo"].as_str().unwrap().to_string(),
                        s["scope"]["ref"].as_str().unwrap().to_string(),
                        s["count"].as_u64().unwrap(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

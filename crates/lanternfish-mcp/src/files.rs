//! `read_file`: a file at a pinned manifest commit, read from the bare
//! mirror with the hardened git of `lanternfish_core::git` (cleared
//! environment, no hooks, no fsmonitor, `safe.directory` scoped). The ref is
//! resolved to the manifest's pinned commit, never to the live mirror ref.

use std::process::Stdio;

use anyhow::{Result, bail};
use lanternfish_core::git::git_cmd;
use lanternfish_core::{RefEntry, RepoEntry};

/// Largest blob `read_file` ever returns: the content ceiling no rule set
/// exceeds (D42). The server passes the index's own per-path cap, which
/// is at most this (review LOW: never more than the index indexes).
pub const MAX_FILE_BYTES: u64 = lanternfish_core::HARD_MAX_CONTENT_BYTES;
/// Most lines one call returns.
pub const MAX_LINES: usize = 500;
/// Longest line returned, in bytes; longer lines are cut and marked.
pub const MAX_LINE_BYTES: usize = 400;

/// A window of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// Lines `(number, text)`, 1-based.
    pub lines: Vec<(usize, String)>,
    /// Lines in the whole file.
    pub total_lines: usize,
    /// The next `offset` to pass, if the file continues.
    pub next_offset: Option<usize>,
    /// Lines that were cut at [`MAX_LINE_BYTES`].
    pub cut_lines: usize,
}

fn git_out(repo: &RepoEntry, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = git_cmd(&repo.mirror_path);
    cmd.args(args).stdin(Stdio::null());
    let out = cmd.output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// Read `path` at `r` (a pinned ref of `repo`) under the index's `rules`.
/// In the server's `read_file` order: existence and kind first (so a
/// missing path or a directory answers the same with or without content
/// globs, and the never list cannot be probed), then the path's verdict (a
/// `never_index_content` glob is refused exactly like an over-cap file,
/// with `excluded_by_config`), then the size against the path's cap (at
/// most [`MAX_FILE_BYTES`]) before the blob is read. `path` must already
/// be canonical ([`crate::scope::canonical_path`]).
pub fn read(
    repo: &RepoEntry,
    r: &RefEntry,
    path: &str,
    offset: usize,
    limit: usize,
    rules: &lanternfish_core::SkipRules,
) -> Result<Window> {
    let spec = format!("{}:{path}", r.commit);
    let kind = match git_out(repo, &["cat-file", "-t", &spec]) {
        Ok(k) => String::from_utf8_lossy(&k).trim().to_owned(),
        Err(_) => bail!(
            "no file {path:?} in {}@{} (pinned commit {}); search with mode=files to find paths",
            repo.repo_id,
            crate::scope::short_ref(&r.name),
            &r.commit[..r.commit.len().min(12)]
        ),
    };
    match kind.as_str() {
        "blob" => {}
        "tree" => {
            bail!("{path:?} is a directory; search with mode=files and file:^{path}/ to list it")
        }
        "commit" => {
            bail!("{path:?} is a git submodule (gitlink); its content is not in this repo (D16)")
        }
        other => bail!("{path:?} is a {other}, not a file"),
    }
    let max_bytes = match rules.path_cap(lanternfish_core::EntryMode::Regular, path.as_bytes()) {
        Ok(cap) => cap.min(MAX_FILE_BYTES),
        Err(v) => bail!(
            "{}: {path:?} is path-only in the index",
            match v.reason() {
                Some(lanternfish_core::SkipReason::Excluded) => "excluded_by_config",
                Some(r) => r.as_str(),
                None => "skipped",
            }
        ),
    };
    let size: u64 = String::from_utf8_lossy(&git_out(repo, &["cat-file", "-s", &spec])?)
        .trim()
        .parse()?;
    if size > max_bytes {
        bail!(
            "file_too_large: {path:?} is {size} bytes (limit {max_bytes}); it is path-only in the index"
        );
    }
    let blob = git_out(repo, &["cat-file", "blob", &spec])?;
    if blob[..blob.len().min(8192)].contains(&0) {
        bail!("binary: {path:?} has a NUL byte in its first 8 KiB; it is path-only in the index");
    }
    Ok(window(&blob, offset, limit))
}

/// Cut a window out of `content` (lines split on `\n` only, as in the index).
pub fn window(content: &[u8], offset: usize, limit: usize) -> Window {
    let offset = offset.max(1);
    let limit = limit.clamp(1, MAX_LINES);
    // One pass: count the lines, keep at most `limit` (review LOW: a slice
    // per line of a 16 MiB file of newlines would be 256 MB).
    let mut total = 0;
    let mut kept: Vec<(u64, &[u8])> = Vec::with_capacity(limit);
    for (n, l) in lanternfish_core::split_lines(content) {
        total = n as usize;
        if total >= offset && kept.len() < limit {
            kept.push((n, l));
        }
    }
    let mut cut = 0;
    let lines = kept
        .iter()
        .map(|(n, l)| {
            let text = if l.len() > MAX_LINE_BYTES {
                cut += 1;
                let mut end = MAX_LINE_BYTES;
                while end > 0 && !l.is_char_boundary_at(end) {
                    end -= 1;
                }
                format!(
                    "{}…[line cut, {} bytes]",
                    String::from_utf8_lossy(&l[..end]),
                    l.len()
                )
            } else {
                String::from_utf8_lossy(l).into_owned()
            };
            (*n as usize, text)
        })
        .collect();
    let end = offset - 1 + limit;
    Window {
        lines,
        total_lines: total,
        next_offset: (end < total).then_some(end + 1),
        cut_lines: cut,
    }
}

/// UTF-8 boundary check on a byte slice (a byte that is not a continuation
/// byte starts a char).
trait CharBoundary {
    fn is_char_boundary_at(&self, i: usize) -> bool;
}

impl CharBoundary for [u8] {
    fn is_char_boundary_at(&self, i: usize) -> bool {
        i >= self.len() || (self[i] & 0xC0) != 0x80
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows() {
        let c = b"a\nb\nc\nd\n";
        let w = window(c, 1, 2);
        assert_eq!(w.lines, vec![(1, "a".into()), (2, "b".into())]);
        assert_eq!(w.total_lines, 4);
        assert_eq!(w.next_offset, Some(3));
        let w = window(c, 3, 10);
        assert_eq!(w.lines.len(), 2);
        assert_eq!(w.next_offset, None);
        let w = window(c, 9, 10);
        assert!(w.lines.is_empty());
        assert_eq!(w.next_offset, None);
        // offset 0 is treated as 1; \r stays in the line.
        let w = window(b"x\r\ny", 0, 5);
        assert_eq!(w.lines, vec![(1, "x\r".into()), (2, "y".into())]);
    }

    #[test]
    fn long_lines_are_cut_on_a_char_boundary() {
        let mut line = "é".repeat(300).into_bytes(); // 600 bytes
        line.push(b'\n');
        let w = window(&line, 1, 1);
        assert_eq!(w.cut_lines, 1);
        assert!(w.lines[0].1.contains("[line cut, 600 bytes]"));
        assert!(!w.lines[0].1.contains('\u{FFFD}'));
    }
}

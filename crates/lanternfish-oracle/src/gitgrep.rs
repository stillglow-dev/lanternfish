//! `git grep` as an oracle per (repo, ref), independent of the manifest
//! walk (strategy P0.2: "1,000/1,000 agreement with `git grep` on random
//! (query, ref) samples").
//!
//! Every other path to truth (rg, grep, rg-direct, the engine, `check`)
//! shares [`lanternfish_core::walk_manifest`]: its `ls-tree` parsing, its
//! ref -> tree -> path expansion and the reverse index built from it. A bug
//! there (a dropped ref, a wrong path) would be invisible to every
//! comparison among them. This oracle asks git itself which lines of which
//! paths of the pinned commit match, so the walk and the expansion are
//! checked against git.
//!
//! What it still shares, on purpose:
//! - the skip rules (the [`SkipRules`] passed in, which must be identical in
//!   every oracle and engine). They are applied *after* `git grep`, to the
//!   files it reported, from `git cat-file` metadata and content. `git grep`
//!   runs with `--text`, because its own `-I` probes only 8000 bytes (ours:
//!   8192) and honours `.gitattributes`; symlinks and submodules it never
//!   searches, matching D16;
//! - the PCRE2 translation ([`crate::pcre::to_pcre2`]) used by GNU grep.
//!
//! The process is killed at a deadline like the other tools.
//!
//! # PCRE2 resource limits
//!
//! Git runs `-P` patterns through the PCRE2 JIT with PCRE2's default 32 KiB
//! JIT stack and has no option or config to enlarge it, so a repeated group
//! over a long line (`^(?:ab)*ZC` on a 1 MiB `abab…` line) makes git die
//! with `pcre2_jit_match failed with error code -46: JIT stack limit
//! reached`, while GNU grep (which grows its JIT stack) and rg answer. On
//! that error the pattern is retried once with PCRE2's `(*NO_JIT)` start
//! option, which git honours (it then calls the interpreter, whose
//! backtracking frames live on the heap). In-pattern `(*LIMIT_MATCH=)` and
//! `(*LIMIT_HEAP=)` can only *lower* PCRE2's limits, so nothing raises the
//! interpreter's match limit further. If the retry still hits a PCRE2
//! resource limit, the outcome is [`GitGrepOutcome::Inconclusive`] with the
//! reason: a resource limit says nothing about the answer and must never
//! count as a disagreement (or as agreement).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::time::Instant;

use anyhow::{Context, bail, ensure};
use lanternfish_core::git::{GitRepo, git_cmd};
use lanternfish_core::{EntryMode, HitKey, Query, RefEntry, RepoEntry, SkipRules};

use crate::pcre;
use crate::tool::{Watched, run_watched};

/// The `git grep` flags and pattern for `q`.
pub fn prepare(q: &Query) -> anyhow::Result<(Vec<&'static str>, String)> {
    let mut flags = Vec::new();
    let pattern = if q.is_regex {
        flags.push("-P");
        pcre::to_pcre2(&q.pattern, !q.case_sensitive)?
    } else if q.pattern.contains('\0') {
        flags.push("-P");
        pcre::to_pcre2(&q.regex_body(), !q.case_sensitive)?
    } else {
        flags.push("-F");
        q.pattern.clone()
    };
    if !q.case_sensitive {
        flags.push("-i");
    }
    Ok((flags, pattern))
}

/// How one `git grep` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitGrepOutcome {
    /// Every matching line of indexed files of the ref, in canonical order.
    Done(Vec<HitKey>),
    /// The deadline passed and git was killed.
    TimedOut,
    /// PCRE2 hit a resource limit (JIT stack, match, depth or heap limit)
    /// even after the `(*NO_JIT)` retry; the reason is git's message.
    Inconclusive(String),
}

/// Whether git's stderr reports a PCRE2 resource limit rather than a real
/// failure (codes -46 JIT stack, -47 match limit, -48 no memory, -52 recursion
/// / depth limit, -53 heap limit, -63 heap limit in older PCRE2).
pub fn pcre2_resource_limit(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    (s.contains("pcre2_jit_match failed") || s.contains("pcre2_match failed"))
        && ["-46", "-47", "-48", "-52", "-53", "-63"]
            .iter()
            .any(|c| s.contains(&format!("error code {c}")))
}

/// Whether git's stderr reports the JIT stack limit (worth a `(*NO_JIT)`
/// retry).
fn jit_stack_limit(stderr: &str) -> bool {
    stderr.contains("error code -46") || stderr.contains("JIT stack limit")
}

/// Parse `git grep -n -z` output for `<rev>`: `<rev>:<path> NUL <line> NUL
/// <text> LF` per matching line (paths may hold any byte but NUL, so the
/// record is read field by field, not split on LF).
fn parse(mut r: impl BufRead, rev: &str) -> anyhow::Result<BTreeMap<Vec<u8>, Vec<u64>>> {
    let prefix = format!("{rev}:");
    let mut out: BTreeMap<Vec<u8>, Vec<u64>> = BTreeMap::new();
    let mut field = Vec::new();
    loop {
        field.clear();
        if r.read_until(0, &mut field)? == 0 {
            break;
        }
        ensure!(field.pop() == Some(0), "git grep: truncated record");
        let path = field
            .strip_prefix(prefix.as_bytes())
            .with_context(|| {
                format!(
                    "git grep: record without {prefix:?}: {:?}",
                    String::from_utf8_lossy(&field)
                )
            })?
            .to_vec();
        field.clear();
        r.read_until(0, &mut field)?;
        ensure!(field.pop() == Some(0), "git grep: truncated record");
        let line: u64 = std::str::from_utf8(&field)?
            .parse()
            .with_context(|| format!("git grep: bad line number {field:?}"))?;
        ensure!(line >= 1, "git grep: line number 0");
        field.clear();
        r.read_until(b'\n', &mut field)?;
        ensure!(
            field.last() == Some(&b'\n'),
            "git grep: truncated line text"
        );
        out.entry(path).or_default().push(line);
    }
    Ok(out)
}

/// `(oid, size, mode)` of `<rev>:<path>` for each path, from
/// `git cat-file --batch-check -Z`.
fn stat_paths(
    repo: &GitRepo,
    rev: &str,
    paths: &[&Vec<u8>],
) -> anyhow::Result<Vec<(String, u64, EntryMode)>> {
    let mut input = Vec::new();
    for p in paths {
        input.extend_from_slice(rev.as_bytes());
        input.push(b':');
        input.extend_from_slice(p);
        input.push(0);
    }
    let mut child = repo
        .command()
        .args([
            "cat-file",
            "-Z",
            "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectmode)",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning git cat-file")?;
    let mut stdin = child.stdin.take().context("no stdin pipe")?;
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output()?;
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("stdin writer panicked"))??;
    if !out.status.success() {
        bail!(
            "git cat-file failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut res = Vec::with_capacity(paths.len());
    let mut recs = out.stdout.split(|&b| b == 0);
    for p in paths {
        let rec = recs.next().context("git cat-file: missing record")?;
        let rec = std::str::from_utf8(rec)
            .with_context(|| format!("git cat-file: bad record for {p:?}"))?;
        let f: Vec<&str> = rec.split(' ').collect();
        let [oid, ty, size, mode] = f[..] else {
            bail!(
                "git cat-file: unexpected record {rec:?} for {:?}",
                String::from_utf8_lossy(p)
            );
        };
        ensure!(ty == "blob", "{:?} is a {ty}", String::from_utf8_lossy(p));
        res.push((
            oid.to_owned(),
            size.parse()?,
            EntryMode::from_octal(mode).with_context(|| format!("bad mode {mode:?}"))?,
        ));
    }
    Ok(res)
}

/// Run `git grep` for `q` on `rf`'s commit in `repo`'s mirror, then keep
/// only the lines of files `rules` index. `q`'s repo filter is the
/// caller's business.
pub fn search_ref(
    repo: &RepoEntry,
    rf: &RefEntry,
    rules: &SkipRules,
    q: &Query,
    deadline: Instant,
) -> anyhow::Result<GitGrepOutcome> {
    q.validate()?;
    let (flags, pattern) = prepare(q)?;
    let git = GitRepo::open(&repo.mirror_path)?;
    let rev = rf.commit.as_str();
    let mut attempt = run_git_grep(repo, rev, &flags, &pattern, deadline)?;
    let pcre = flags.contains(&"-P");
    let mut retried = false;
    if pcre
        && let Attempt::Failed { stderr, .. } = &attempt
        && jit_stack_limit(stderr)
    {
        let no_jit = format!("(*NO_JIT){pattern}");
        attempt = run_git_grep(repo, rev, &flags, &no_jit, deadline)?;
        retried = true;
    }
    let per_path = match attempt {
        Attempt::TimedOut => return Ok(GitGrepOutcome::TimedOut),
        Attempt::Failed { status, stderr } if pcre && pcre2_resource_limit(&stderr) => {
            return Ok(GitGrepOutcome::Inconclusive(format!(
                "git grep hit a PCRE2 resource limit ({status}){}: {}",
                if retried { " even with (*NO_JIT)" } else { "" },
                stderr.trim()
            )));
        }
        Attempt::Failed { status, stderr } => bail!(
            "git grep failed ({status}) on pattern {pattern:?}: {}",
            stderr.trim()
        ),
        Attempt::Done(per_path) => per_path,
    };
    let paths: Vec<&Vec<u8>> = per_path.keys().collect();
    let stats = stat_paths(&git, rev, &paths)?;
    let mut reader = git.blob_reader()?;
    let mut hits = Vec::new();
    for ((path, lines), (oid, size, mode)) in per_path.iter().zip(stats) {
        let verdict = match rules.pre_classify(mode, size, path) {
            Some(v) => v,
            None => {
                let content = reader
                    .read(&oid)?
                    .with_context(|| format!("missing blob {oid}"))?;
                rules.classify(mode, size, path, &content)
            }
        };
        if !verdict.is_indexed() {
            continue;
        }
        let path = String::from_utf8(path.clone()).context("indexed path is not UTF-8")?;
        let mut lines = lines.clone();
        lines.sort_unstable();
        lines.dedup();
        for line_number in lines {
            hits.push(HitKey {
                repo: repo.repo_id.clone(),
                ref_name: rf.name.clone(),
                path: path.clone(),
                line_number,
            });
        }
    }
    hits.sort_unstable();
    Ok(GitGrepOutcome::Done(hits))
}

/// One `git grep` process.
enum Attempt {
    Done(BTreeMap<Vec<u8>, Vec<u64>>),
    Failed {
        status: std::process::ExitStatus,
        stderr: String,
    },
    TimedOut,
}

fn run_git_grep(
    repo: &RepoEntry,
    rev: &str,
    flags: &[&str],
    pattern: &str,
    deadline: Instant,
) -> anyhow::Result<Attempt> {
    let mut cmd = git_cmd(&repo.mirror_path);
    cmd.args(["grep", "-n", "-z", "--text", "--threads=1", "--no-color"])
        .args(flags)
        .arg("-e")
        .arg(pattern)
        .arg(rev)
        .arg("--");
    let (status, stderr, parsed) = match run_watched(cmd, "git grep", deadline, |out| {
        parse(BufReader::new(out), rev)
    })? {
        Watched::TimedOut => return Ok(Attempt::TimedOut),
        Watched::Done {
            status,
            stderr,
            parsed,
        } => (status, stderr, parsed),
    };
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    match status.code() {
        Some(0 | 1) if stderr.is_empty() => {}
        _ => return Ok(Attempt::Failed { status, stderr }),
    }
    let per_path = parsed?;
    ensure!(
        status.code() == Some(0) || per_path.is_empty(),
        "git grep exited 1 (no match) but printed matches"
    );
    Ok(Attempt::Done(per_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_pcre2_resource_limits() {
        for msg in [
            "fatal: pcre2_jit_match failed with error code -46: JIT stack limit reached",
            "fatal: pcre2_match failed with error code -47: match limit exceeded",
            "fatal: pcre2_match failed with error code -63: heap limit exceeded",
        ] {
            assert!(pcre2_resource_limit(msg), "{msg}");
        }
        assert!(jit_stack_limit(
            "fatal: pcre2_jit_match failed with error code -46: JIT stack limit reached"
        ));
        for msg in [
            "fatal: bad revision",
            "fatal: pcre2_match failed with error code -2: partial match",
            "",
        ] {
            assert!(!pcre2_resource_limit(msg), "{msg}");
        }
    }

    #[test]
    fn parses_records_with_odd_paths() {
        let rev = "c0ffee";
        let out = b"c0ffee:a.txt\x003\x00x\x00y\nc0ffee:dir/new\nline\x0012\x00z\r\nc0ffee:a.txt\x001\x00\n";
        let p = parse(&out[..], rev).unwrap();
        assert_eq!(p[&b"a.txt".to_vec()], vec![3, 1]);
        assert_eq!(p[&b"dir/new\nline".to_vec()], vec![12]);
        assert!(parse(&b"other:a\x001\x00x\n"[..], rev).is_err());
        assert!(parse(&b"c0ffee:a\x001\x00x"[..], rev).is_err());
    }
}

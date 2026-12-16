//! The history oracles O1 to O4 (`design/history.md` §3.1, §3.2).
//!
//! Each is built from plain git reads and the shared definitions only, and
//! independently of how the walker (`lanternfish_core::git::history`)
//! reads the same facts:
//!
//! | Oracle | Reads | The walker reads |
//! |---|---|---|
//! | O1 commits | `rev-list`, then `log --no-walk --format` (git's own field rendering) | `rev-list --timestamp --parents`, raw objects through `cat-file --batch` |
//! | O1 file diffs | one `diff-tree` per commit | one `diff-tree --stdin` stream |
//! | O1 diff search | `patch::diff_lines` over both blobs, content rules per side, the product's regex | (S5) |
//! | O2 | `log -G` | (a cross-check of O1, not an oracle) |
//! | O3 file history | `log --full-history --no-merges --no-renames` with `core.commitGraph=false` | enumeration and a pathspec-limited `diff-tree` stream |
//! | O4 blame | `blame --line-porcelain` | `blame --porcelain` |
//!
//! Every command carries H9's fixed configuration through
//! [`lanternfish_core::git::history::history_command`], and every walk
//! starts from ids on standard input (H1). The oracle has no deadline or
//! byte cap: it is test-side.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use lanternfish_core::git::history::{history_command, unquote_c};
use lanternfish_core::git::{GitRepo, git_binary};
use lanternfish_core::patch::{Op, diff_lines, lines};
use lanternfish_core::{EntryMode, HashAlgo, Query, SkipRules, Verdict};

/// A commit as O1 sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OCommit {
    /// Id.
    pub id: String,
    /// Parent ids.
    pub parents: Vec<String>,
    /// `%an`.
    pub author_name: Vec<u8>,
    /// `%ae`.
    pub author_email: Vec<u8>,
    /// `%at`.
    pub author_time: i64,
    /// `%cn`.
    pub committer_name: Vec<u8>,
    /// `%ce`.
    pub committer_email: Vec<u8>,
    /// `%ct`, the order key.
    pub committer_time: i64,
    /// `%B`. Names, emails and the message are re-encoded to UTF-8 by
    /// git (`--encoding=UTF-8`, iconv): an independent decoding the
    /// walker's canonical form (L5) must agree with.
    pub message: Vec<u8>,
}

/// One file diff of a non-merge commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OFileDiff {
    /// Old mode, `000000` when added.
    pub old_mode: String,
    /// New mode, `000000` when deleted.
    pub new_mode: String,
    /// Old blob id.
    pub old_oid: String,
    /// New blob id.
    pub new_oid: String,
    /// Status letter.
    pub status: u8,
    /// Path bytes.
    pub path: Vec<u8>,
}

/// A diff-search hit: one `+` or `-` line.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiffHit {
    /// The commit.
    pub commit: String,
    /// The path.
    pub path: Vec<u8>,
    /// `-` (old side) or `+` (new side).
    pub sign: u8,
    /// 1-based line number on that side.
    pub line: usize,
    /// The line, without its newline.
    pub text: Vec<u8>,
}

/// A file diff that diff search could not look into, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathOnly {
    /// The commit.
    pub commit: String,
    /// The path.
    pub path: Vec<u8>,
    /// The first side's skip verdict.
    pub verdict: Verdict,
}

/// Metadata terms for `type:commit` (§7.1), matched in Rust.
#[derive(Debug, Clone, Default)]
pub struct CommitFilter {
    /// `author:` over `name <email>`.
    pub author: Option<regex::bytes::Regex>,
    /// `message:` over the message (UTF-8, as [`OCommit::message`]).
    pub message: Option<regex::bytes::Regex>,
    /// `after:`: committer time at or after.
    pub after: Option<i64>,
    /// `before:`: committer time at or before.
    pub before: Option<i64>,
}

/// One line of O4's blame (`--line-porcelain`: every field on every line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OBlameLine {
    /// Commit.
    pub commit: String,
    /// Line in that commit's file.
    pub orig_line: u32,
    /// Line in the blamed file.
    pub final_line: u32,
    /// `author`.
    pub author: Vec<u8>,
    /// `author-mail`.
    pub author_mail: Vec<u8>,
    /// `author-time`.
    pub author_time: i64,
    /// `committer`.
    pub committer: Vec<u8>,
    /// `committer-mail`.
    pub committer_mail: Vec<u8>,
    /// `committer-time`.
    pub committer_time: i64,
    /// `summary`.
    pub summary: Vec<u8>,
    /// `boundary`.
    pub boundary: bool,
    /// `previous`.
    pub previous: Option<(String, Vec<u8>)>,
    /// `filename`.
    pub filename: Vec<u8>,
    /// The line.
    pub text: Vec<u8>,
}

/// The history oracles over one bare repository.
#[derive(Debug, Clone)]
pub struct HistoryOracle {
    git_dir: PathBuf,
    algo: HashAlgo,
}

fn check_id(id: &str, algo: HashAlgo) -> Result<()> {
    if id.len() == algo.hex_len() && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        bail!("not a full {algo} id: {id:?}")
    }
}

fn stdin_ids(ids: &[&str], algo: HashAlgo) -> Result<Vec<u8>> {
    if ids.is_empty() {
        // H1: an empty set never reaches git (`log --stdin` would walk HEAD).
        bail!("empty id set");
    }
    let mut s = Vec::new();
    for id in ids {
        check_id(id, algo)?;
        s.extend_from_slice(id.as_bytes());
        s.push(b'\n');
    }
    Ok(s)
}

impl HistoryOracle {
    /// The oracles over `git_dir`.
    pub fn new(git_dir: impl Into<PathBuf>, algo: HashAlgo) -> HistoryOracle {
        HistoryOracle {
            git_dir: git_dir.into(),
            algo,
        }
    }

    /// The repository.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    fn git(&self, pre: &[&str], args: Vec<OsString>, stdin: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut cmd = history_command(&git_binary(), &self.git_dir, self.algo);
        for c in pre {
            cmd.arg("-c").arg(c);
        }
        cmd.args(&args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("spawn git")?;
        let writer = match (stdin, child.stdin.take()) {
            (Some(data), Some(mut w)) => {
                let data = data.to_vec();
                Some(std::thread::spawn(move || w.write_all(&data)))
            }
            _ => None,
        };
        let out = child.wait_with_output().context("git")?;
        if let Some(w) = writer {
            w.join().map_err(|_| anyhow!("stdin writer panicked"))??;
        }
        if !out.status.success() {
            bail!(
                "git {:?} failed: {}",
                args.first(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out.stdout)
    }

    /// O1's commits in scope: every commit reachable from `tips`, merges
    /// included, sorted by (committer time descending, id ascending).
    pub fn commits(&self, tips: &[&str]) -> Result<Vec<OCommit>> {
        let ids = self.git(
            &[],
            os(&["rev-list", "--stdin", "--end-of-options"]),
            Some(&stdin_ids(tips, self.algo)?),
        )?;
        let ids: Vec<String> = String::from_utf8(ids)?.lines().map(str::to_owned).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let out = self.git(
            &[],
            os(&[
                "log",
                "--no-walk=unsorted",
                "--encoding=UTF-8",
                "--no-notes",
                "--no-decorate",
                "-z",
                "--format=%H%n%P%n%an%n%ae%n%at%n%cn%n%ce%n%ct%n%B",
                "--stdin",
                "--end-of-options",
            ]),
            Some(&stdin_ids(&refs, self.algo)?),
        )?;
        let mut commits = Vec::new();
        for rec in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let mut f = rec.splitn(9, |&b| b == b'\n');
            let mut next = || f.next().ok_or_else(|| anyhow!("short log record"));
            let id = String::from_utf8(next()?.to_vec())?;
            let parents = String::from_utf8(next()?.to_vec())?
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            let author_name = next()?.to_vec();
            let author_email = next()?.to_vec();
            let author_time = std::str::from_utf8(next()?)?.parse()?;
            let committer_name = next()?.to_vec();
            let committer_email = next()?.to_vec();
            let committer_time = std::str::from_utf8(next()?)?.parse()?;
            let message = next()?.to_vec();
            commits.push(OCommit {
                id,
                parents,
                author_name,
                author_email,
                author_time,
                committer_name,
                committer_email,
                committer_time,
                message,
            });
        }
        if commits.len() != ids.len() {
            bail!("log listed {} of {} commits", commits.len(), ids.len());
        }
        commits.sort_by(|a, b| {
            b.committer_time
                .cmp(&a.committer_time)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(commits)
    }

    /// O1's file diffs of one commit, sorted by path bytes: against its
    /// only parent, or the empty tree for a root. A merge has none
    /// (LD-H3).
    pub fn file_diffs(&self, commit: &OCommit) -> Result<Vec<OFileDiff>> {
        if commit.parents.len() > 1 {
            return Ok(Vec::new());
        }
        let out = self.git(
            &[],
            os(&[
                "diff-tree",
                "-r",
                "--no-renames",
                "--root",
                "-z",
                "--stdin",
                "--end-of-options",
            ]),
            Some(&stdin_ids(&[&commit.id], self.algo)?),
        )?;
        let mut toks = out.split(|&b| b == 0).filter(|t| !t.is_empty());
        let mut diffs = Vec::new();
        match toks.next() {
            None => return Ok(diffs),
            Some(h) if h == commit.id.as_bytes() => {}
            Some(h) => bail!(
                "unexpected diff-tree header {:?}",
                String::from_utf8_lossy(h)
            ),
        }
        while let Some(meta) = toks.next() {
            let meta = std::str::from_utf8(meta.strip_prefix(b":").context("meta")?)?;
            let f: Vec<&str> = meta.split(' ').collect();
            if f.len() != 5 {
                bail!("bad diff-tree record {meta:?}");
            }
            let path = toks.next().context("path")?.to_vec();
            diffs.push(OFileDiff {
                old_mode: f[0].to_owned(),
                new_mode: f[1].to_owned(),
                old_oid: f[2].to_owned(),
                new_oid: f[3].to_owned(),
                status: f[4].as_bytes()[0],
                path,
            });
        }
        diffs.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(diffs)
    }

    /// O1, diff search: every `+`/`-` line of every non-merge commit's
    /// file diffs, in §3.1's row order, where every present side
    /// classifies as `Index` under `rules` (H4) and the line matches
    /// `query` with the product's regex (`Query::effective_regex` over
    /// `regex::bytes`). The patch is `patch::diff_lines`, the one diff
    /// implementation `patch::unified` renders. Also returns the file
    /// diffs that were path-only.
    pub fn diff_search(
        &self,
        tips: &[&str],
        rules: &SkipRules,
        query: &Query,
    ) -> Result<(Vec<DiffHit>, Vec<PathOnly>)> {
        let re = regex::bytes::Regex::new(&query.effective_regex())?;
        let repo = GitRepo::open(&self.git_dir)?;
        let mut blobs = repo.blob_reader()?;
        let mut hits = Vec::new();
        let mut skipped = Vec::new();
        for c in self.commits(tips)? {
            for d in self.file_diffs(&c)? {
                let sides: Vec<(&str, &str)> =
                    [(&d.old_mode, &d.old_oid), (&d.new_mode, &d.new_oid)]
                        .into_iter()
                        .filter(|(m, _)| *m != "000000")
                        .map(|(m, o)| (m.as_str(), o.as_str()))
                        .collect();
                let mut contents = Vec::new();
                let mut skip = None;
                for (mode, oid) in &sides {
                    let mode = EntryMode::from_octal(mode).context("mode")?;
                    if !matches!(mode, EntryMode::Regular | EntryMode::Executable) {
                        skip = Some(rules.classify(mode, 0, &d.path, b""));
                        break;
                    }
                    let content = blobs.read(oid)?.context("blob missing")?;
                    let v = rules.classify(mode, content.len() as u64, &d.path, &content);
                    if !v.is_indexed() {
                        skip = Some(v);
                        break;
                    }
                    contents.push(content);
                }
                if let Some(verdict) = skip {
                    skipped.push(PathOnly {
                        commit: c.id.clone(),
                        path: d.path.clone(),
                        verdict,
                    });
                    continue;
                }
                let empty = Vec::new();
                let (old, new) = match (d.old_mode != "000000", d.new_mode != "000000") {
                    (true, true) => (&contents[0], &contents[1]),
                    (true, false) => (&contents[0], &empty),
                    (false, true) => (&empty, &contents[0]),
                    (false, false) => bail!("a file diff with no side"),
                };
                let (a, b) = (lines(old), lines(new));
                for op in diff_lines(&a, &b, lanternfish_core::patch::MAX_EDITS) {
                    let (sign, i, l) = match op {
                        Op::Delete(i) => (b'-', i, a[i]),
                        Op::Insert(j) => (b'+', j, b[j]),
                        Op::Equal(..) => continue,
                    };
                    let text = l.strip_suffix(b"\n").unwrap_or(l);
                    if re.is_match(text) {
                        hits.push(DiffHit {
                            commit: c.id.clone(),
                            path: d.path.clone(),
                            sign,
                            line: i + 1,
                            text: text.to_vec(),
                        });
                    }
                }
            }
        }
        Ok((hits, skipped))
    }

    /// O1, commit search: the commits in scope matching `filter`, in
    /// §3.1's order. Merges included.
    pub fn commit_search(&self, tips: &[&str], filter: &CommitFilter) -> Result<Vec<String>> {
        Ok(self
            .commits(tips)?
            .into_iter()
            .filter(|c| {
                let mut who = c.author_name.clone();
                who.extend_from_slice(b" <");
                who.extend_from_slice(&c.author_email);
                who.push(b'>');
                filter.author.as_ref().is_none_or(|r| r.is_match(&who))
                    && filter
                        .message
                        .as_ref()
                        .is_none_or(|r| r.is_match(&c.message))
                    && filter.after.is_none_or(|t| c.committer_time >= t)
                    && filter.before.is_none_or(|t| c.committer_time <= t)
            })
            .map(|c| c.id)
            .collect())
    }

    /// O2, the cross-check: `git log -G<pattern> --no-renames` from
    /// `tips`. Agrees with O1's commit set on literal patterns over
    /// repositories with no never-index globs, no over-cap and no binary
    /// files touched by the pattern (§3.2).
    pub fn log_g(&self, tips: &[&str], pattern: &str) -> Result<BTreeSet<String>> {
        let mut a = vec![
            OsString::from("log"),
            OsString::from(format!("-G{pattern}")),
        ];
        a.extend(os(&[
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-notes",
            "--format=%H",
            "--stdin",
            "--end-of-options",
        ]));
        let out = self.git(&[], a, Some(&stdin_ids(tips, self.algo)?))?;
        Ok(String::from_utf8(out)?.lines().map(str::to_owned).collect())
    }

    /// O3, file history: `log --full-history --no-merges --no-renames` of
    /// `path` from `tip`, with `core.commitGraph=false` so it is
    /// independent of the Bloom filters the walker may use (I-L5). In
    /// git's output order; compare as a set and against §3.1's order.
    pub fn file_history(&self, tip: &str, path: &[u8]) -> Result<Vec<String>> {
        let mut a = os(&[
            "log",
            "--full-history",
            "--no-merges",
            "--no-renames",
            "--no-notes",
            "--format=%H",
            "--stdin",
            "--end-of-options",
            "--",
        ]);
        a.push(OsString::from_vec(path.to_vec()));
        let out = self.git(
            &["core.commitGraph=false"],
            a,
            Some(&stdin_ids(&[tip], self.algo)?),
        )?;
        Ok(String::from_utf8(out)?.lines().map(str::to_owned).collect())
    }

    /// O4, blame: `blame --line-porcelain <tip> -- <path>`, parsed line by
    /// line (every field repeated on every line).
    pub fn blame(&self, tip: &str, path: &[u8]) -> Result<Vec<OBlameLine>> {
        check_id(tip, self.algo)?;
        let mut a = os(&["blame", "--line-porcelain", tip, "--"]);
        a.push(OsString::from_vec(path.to_vec()));
        let out = self.git(&[], a, None)?;
        let mut res = Vec::new();
        let mut it = out.split(|&b| b == b'\n');
        while let Some(h) = it.next() {
            if h.is_empty() {
                continue;
            }
            let hs = std::str::from_utf8(h)?;
            let f: Vec<&str> = hs.split(' ').collect();
            if f.len() < 3 {
                bail!("bad blame header {hs:?}");
            }
            let mut l = OBlameLine {
                commit: f[0].to_owned(),
                orig_line: f[1].parse()?,
                final_line: f[2].parse()?,
                author: Vec::new(),
                author_mail: Vec::new(),
                author_time: 0,
                committer: Vec::new(),
                committer_mail: Vec::new(),
                committer_time: 0,
                summary: Vec::new(),
                boundary: false,
                previous: None,
                filename: Vec::new(),
                text: Vec::new(),
            };
            loop {
                let kv = it.next().context("truncated blame")?;
                if let Some(t) = kv.strip_prefix(b"\t") {
                    l.text = t.to_vec();
                    break;
                }
                let sp = kv.iter().position(|&b| b == b' ').unwrap_or(kv.len());
                let (k, v) = (&kv[..sp], kv.get(sp + 1..).unwrap_or_default());
                let num = |v: &[u8]| -> Result<i64> { Ok(std::str::from_utf8(v)?.parse()?) };
                match k {
                    b"author" => l.author = v.to_vec(),
                    b"author-mail" => l.author_mail = v.to_vec(),
                    b"author-time" => l.author_time = num(v)?,
                    b"committer" => l.committer = v.to_vec(),
                    b"committer-mail" => l.committer_mail = v.to_vec(),
                    b"committer-time" => l.committer_time = num(v)?,
                    b"summary" => l.summary = v.to_vec(),
                    b"boundary" => l.boundary = true,
                    b"filename" => l.filename = unquote_c(v).context("filename")?,
                    b"previous" => {
                        let s = v.iter().position(|&b| b == b' ').context("previous")?;
                        l.previous = Some((
                            String::from_utf8(v[..s].to_vec())?,
                            unquote_c(&v[s + 1..]).context("previous path")?,
                        ));
                    }
                    _ => {}
                }
            }
            res.push(l);
        }
        Ok(res)
    }
}

fn os(a: &[&str]) -> Vec<OsString> {
    a.iter().map(OsString::from).collect()
}

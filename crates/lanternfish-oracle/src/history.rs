//! The history oracles O1 to O6 (`design/history.md` §3.1, §3.2; O5 and
//! O6 are line history over every parent).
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
//! | O5 line history | `rev-list --topo-order --parents`, one `diff-tree -U0` per edge, line sets | `log -L`, then (where a merge may hide a change) interval sets over a `diff-tree --stdin` stream |
//! | O6 line history | plain `log -L` along each root path, merges grafted to one parent: git maps every range | as O5 |
//!
//! Every command carries H9's fixed configuration through
//! [`lanternfish_core::git::history::history_command`], and every walk
//! starts from ids on standard input (H1). The oracle has no deadline or
//! byte cap: it is test-side.

use std::collections::{BTreeMap, BTreeSet};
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
        self.git_grafted(None, pre, args, stdin)
    }

    /// [`Self::git`], with `GIT_GRAFT_FILE` pointing at `graft` instead of
    /// the hardened path that cannot exist (O6 only).
    fn git_grafted(
        &self,
        graft: Option<&Path>,
        pre: &[&str],
        args: Vec<OsString>,
        stdin: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let mut cmd = history_command(&git_binary(), &self.git_dir, self.algo);
        if let Some(g) = graft {
            cmd.env("GIT_GRAFT_FILE", g);
            cmd.arg("-c").arg("advice.graftFileDeprecated=false");
        }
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
        self.blame_with(&[], tip, path)
    }

    /// [`Self::blame`] with its diffs aligned as `log -L` aligns them
    /// ([`LINE_LOG_DIFF`]), for O5's cross-check only: O4 keeps the
    /// product's alignment.
    pub fn blame_as_line_log(&self, tip: &str, path: &[u8]) -> Result<Vec<OBlameLine>> {
        self.blame_with(LINE_LOG_DIFF, tip, path)
    }

    fn blame_with(&self, opts: &[&str], tip: &str, path: &[u8]) -> Result<Vec<OBlameLine>> {
        check_id(tip, self.algo)?;
        let mut a = os(&["blame", "--line-porcelain"]);
        a.extend(os(opts));
        a.extend(os(&[tip, "--"]));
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

/// O5's answer: the commits whose change touched a line range, every
/// parent followed at every merge.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OLineHistory {
    /// Non-merge commits (roots included) whose diff against their parent,
    /// or the empty tree, touches the range as it stood in that commit.
    /// "Touches" is defined by the diff as `log -L` aligns it
    /// ([`LINE_LOG_DIFF`]): where lines repeat, other alignments (blame's,
    /// with the indent heuristic) can name a different commit.
    pub commits: BTreeSet<String>,
    /// Merges whose range differs from every parent's (`log -L` lists
    /// these).
    pub merges_changed: BTreeSet<String>,
    /// Merges whose range is unchanged against at least one parent:
    /// `log -L` follows only one such parent there and drops the others,
    /// so these are where it can lose commits.
    pub merges_one_side: BTreeSet<String>,
    /// The line ranges of each commit in `commits`.
    pub ranges: BTreeMap<String, BTreeSet<ORange>>,
}

/// A range of lines that a commit changed: where it was in the parent and
/// where it is in the commit. A side with no lines starts at 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ORange {
    /// First line in the parent.
    pub old_start: u32,
    /// Lines in the parent.
    pub old_len: u32,
    /// First line in the commit.
    pub new_start: u32,
    /// Lines in the commit.
    pub new_len: u32,
}

/// One entry of a `log -L`: the commit, whether it is a merge, its ranges.
type LineLogRow = (String, bool, Vec<ORange>);

/// The diff options `log -L` uses, whatever the configuration: git's
/// line-log runs its own diff with every option at its default, so it
/// aligns as plain myers without the indent heuristic. Observed on git
/// 2.56.1: neither `diff.algorithm`, `diff.indentHeuristic` nor the
/// `--histogram`, `--patience`, `--minimal` or `--[no-]indent-heuristic`
/// options change which commits it lists, while the same options do move
/// `diff-tree`'s and blame's hunks where lines repeat. Given on the
/// command line, they outrank any `-c` or repository config.
pub const LINE_LOG_DIFF: &[&str] = &["--diff-algorithm=myers", "--no-indent-heuristic"];

/// A `-U0` hunk: old and new start and length, as git prints them.
#[derive(Debug, Clone, Copy)]
struct Hunk {
    old_start: u32,
    old_len: u32,
    new_start: u32,
    new_len: u32,
}

impl HistoryOracle {
    /// O5, line history over every parent (backlog R156): the commits that
    /// changed lines `start..=end` of `path` at `tip`, by a walk of the
    /// whole ancestry (`rev-list --topo-order --parents`, so a child comes
    /// before its parents) carrying a set of lines per commit. Across each
    /// child-to-parent edge the set is mapped back through git's own
    /// `diff-tree -U0` of the two blobs, aligned as `log -L` aligns its
    /// diffs ([`LINE_LOG_DIFF`]): an unchanged line maps one to one,
    /// a hunk that touches the set brings in its whole old side, and a pure
    /// deletion touches it when it falls between two lines of the set.
    /// Every parent of a merge is followed; a commit reached from several
    /// children takes the union. A commit's ranges are the runs of
    /// consecutive lines in its set that a hunk touches, each with the lines
    /// it maps to in the parent. It never reads the walker's code or
    /// `log -L`, only plain diffs, so it is independent of the product;
    /// its agreement with `log -L` where `log -L` cannot lose a parent is
    /// the calibration test.
    pub fn line_history(
        &self,
        tip: &str,
        path: &[u8],
        start: u32,
        end: u32,
    ) -> Result<OLineHistory> {
        self.line_walk(tip, path, start, end, true)
    }

    /// O5's walk under git's merge rule, for calibration only: at a merge
    /// whose range is unchanged against some parent, follow only the first
    /// such parent (as `log -L` does). Its commits and its
    /// `merges_changed` must equal plain `log -L`'s on every history; any
    /// difference is a fault in O5's mapping, which this shares.
    pub fn line_history_git_rule(
        &self,
        tip: &str,
        path: &[u8],
        start: u32,
        end: u32,
    ) -> Result<OLineHistory> {
        self.line_walk(tip, path, start, end, false)
    }

    fn line_walk(
        &self,
        tip: &str,
        path: &[u8],
        start: u32,
        end: u32,
        every_parent: bool,
    ) -> Result<OLineHistory> {
        if start == 0 || end < start {
            bail!("bad range {start}..={end}");
        }
        let order = self.children_first(tip)?;
        let mut sets: std::collections::HashMap<String, BTreeSet<u32>> = Default::default();
        sets.insert(tip.to_owned(), (start..=end).collect());
        let mut res = OLineHistory::default();
        for (id, parents) in &order {
            let Some(set) = sets.remove(id) else { continue };
            if set.is_empty() {
                continue;
            }
            if parents.is_empty() {
                res.commits.insert(id.clone());
                res.ranges.insert(id.clone(), run_ranges(&set, None)?);
                continue;
            }
            let mut touched_by = 0;
            let mut per_parent = Vec::new();
            for p in parents {
                let hunks = self.hunks(p, id, path)?;
                if parents.len() == 1 {
                    let ranges = run_ranges(&set, hunks.as_deref())?;
                    if !ranges.is_empty() {
                        res.ranges.insert(id.clone(), ranges);
                    }
                }
                let (touched, mapped) = match hunks {
                    None => (true, BTreeSet::new()),
                    Some(hunks) => map_lines(&set, &hunks),
                };
                touched_by += usize::from(touched);
                per_parent.push((p, touched, mapped));
            }
            if !every_parent && parents.len() > 1 {
                if let Some(i) = per_parent.iter().position(|(_, t, _)| !t) {
                    per_parent = vec![per_parent.swap_remove(i)];
                }
            }
            for (p, _, mapped) in per_parent {
                sets.entry(p.clone()).or_default().extend(mapped);
            }
            match (parents.len(), touched_by) {
                (1, 1) => {
                    res.commits.insert(id.clone());
                }
                (1, _) => {}
                (n, t) if t == n => {
                    res.merges_changed.insert(id.clone());
                }
                _ => {
                    res.merges_one_side.insert(id.clone());
                }
            }
        }
        Ok(res)
    }

    /// Every commit of `tip`'s history with its parents, children first.
    fn children_first(&self, tip: &str) -> Result<Vec<(String, Vec<String>)>> {
        let out = self.git(
            &[],
            os(&[
                "rev-list",
                "--topo-order",
                "--parents",
                "--stdin",
                "--end-of-options",
            ]),
            Some(&stdin_ids(&[tip], self.algo)?),
        )?;
        let mut order = Vec::new();
        for line in String::from_utf8(out)?.lines() {
            let mut f = line.split(' ').map(str::to_owned);
            let id = f.next().ok_or_else(|| anyhow!("empty rev-list line"))?;
            order.push((id, f.collect::<Vec<_>>()));
        }
        Ok(order)
    }

    /// The one kind of commit O5 lists and O6 does not, by construction:
    /// two sides bring neighbouring lines of the range to a commit that
    /// only deleted what stood between them. O5 carries the union of the
    /// sides, which holds both lines, so the deletion touches it; on each
    /// path alone one of the two is missing. This walk carries the line set
    /// of every single path apart, and returns the commits with one parent
    /// whose diff touches the union of those sets and none of them. A hunk
    /// with lines of its own that touches a union touches one of its sets,
    /// so only pure deletions can qualify. A commit that is reached only
    /// through the lines such a deletion removed is not returned: no path's
    /// set has them. There are at most as many sets as paths, so ask only
    /// where [`Self::line_history_paths`] answers.
    pub fn line_history_between_sides(
        &self,
        tip: &str,
        path: &[u8],
        start: u32,
        end: u32,
    ) -> Result<BTreeSet<String>> {
        if start == 0 || end < start {
            bail!("bad range {start}..={end}");
        }
        type Sets = BTreeSet<BTreeSet<u32>>;
        let mut sets: std::collections::HashMap<String, Sets> = Default::default();
        sets.insert(tip.to_owned(), Sets::from([(start..=end).collect()]));
        let mut res = BTreeSet::new();
        for (id, parents) in self.children_first(tip)? {
            let Some(alone) = sets.remove(&id) else {
                continue;
            };
            for p in &parents {
                let Some(hunks) = self.hunks(p, &id, path)? else {
                    continue;
                };
                let mut touched = false;
                for set in &alone {
                    let (t, mapped) = map_lines(set, &hunks);
                    touched |= t;
                    if !mapped.is_empty() {
                        sets.entry(p.clone()).or_default().insert(mapped);
                    }
                }
                let union: BTreeSet<u32> = alone.iter().flatten().copied().collect();
                if parents.len() == 1 && !touched && map_lines(&union, &hunks).0 {
                    res.insert(id.clone());
                }
            }
        }
        Ok(res)
    }

    /// A cross-check of O5, not an oracle (as O2 is of O1): plain
    /// `log -L<start>,<end>:<path> --no-renames` from `tip`, as (commit,
    /// is a merge) in git's order. Its commits and merges are within O5's,
    /// and equal them where no merge in O5's walk is unchanged against one
    /// parent and changed against another; this holds because O5 diffs
    /// with `log -L`'s own alignment ([`LINE_LOG_DIFF`]). Under another
    /// alignment it fails on content with repeated lines, even with no
    /// merge.
    pub fn line_log(
        &self,
        tip: &str,
        path: &[u8],
        start: u32,
        end: u32,
    ) -> Result<Vec<(String, bool)>> {
        let rows = self.line_log_grafted(None, tip, path, start, end)?;
        Ok(rows.into_iter().map(|(id, m, _)| (id, m)).collect())
    }

    fn line_log_grafted(
        &self,
        graft: Option<&Path>,
        tip: &str,
        path: &[u8],
        start: u32,
        end: u32,
    ) -> Result<Vec<LineLogRow>> {
        let mut l = format!("-L{start},{end}:").into_bytes();
        l.extend_from_slice(path);
        let mut a = os(&["log"]);
        a.push(OsString::from_vec(l));
        // The walk aligns this way by itself; the patch must be told to.
        a.extend(os(LINE_LOG_DIFF));
        a.extend(os(&[
            "--no-renames",
            "--no-notes",
            "--no-decorate",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--format=%x00%H %P",
            "--stdin",
            "--end-of-options",
        ]));
        let out = self.git_grafted(graft, &[], a, Some(&stdin_ids(&[tip], self.algo)?))?;
        let mut res: Vec<LineLogRow> = Vec::new();
        for line in out.split(|&b| b == b'\n') {
            if line.starts_with(b"@@ -") {
                // Content lines have a prefix, so this is a header.
                let h = parse_hunk(line)?;
                let row = res.last_mut().context("hunk before a commit")?;
                row.2.push(ORange {
                    old_start: if h.old_len == 0 { 0 } else { h.old_start },
                    old_len: h.old_len,
                    new_start: h.new_start,
                    new_len: h.new_len,
                });
            } else if let Some(h) = line.strip_prefix(b"\0") {
                let h = std::str::from_utf8(h)?;
                let mut f = h.split(' ').filter(|s| !s.is_empty());
                let id = f.next().context("log -L header")?.to_owned();
                res.push((id, f.count() > 1, Vec::new()));
            }
        }
        Ok(res)
    }

    /// O6, line history over every parent by git's own range mapping
    /// (backlog R156 stage 2): an oracle that shares no line arithmetic
    /// with O5 or the product. It lists every path from `tip` to a root
    /// (a choice of one parent at each merge), and for each runs plain
    /// `log -L` with a graft file that leaves each merge on the path only
    /// its chosen parent. The history git then walks has no merge, so git's
    /// merge rule cannot drop a side, and git maps the range across every
    /// edge itself. A commit is in the answer when some path lists it; a
    /// merge is changed when, for each of its real parents, a path through
    /// that parent lists it (its range differs from that parent's).
    /// `merges_one_side` is left empty. A commit's ranges are those git
    /// prints on each path, so ranges of two paths can overlap.
    ///
    /// It differs from O5 by construction in one corner: O5 (as `log -L`
    /// at a commit reached from several children) carries the union of the
    /// ranges, while each path here carries its own. A pure deletion that
    /// falls between two lines of the range touches it only when both lines
    /// are in one set, so it can touch the union and no single path's
    /// range ([`Self::line_history_between_sides`]). `None` when there are more than `max_paths` paths.
    pub fn line_history_paths(
        &self,
        tip: &str,
        path: &[u8],
        start: u32,
        end: u32,
        max_paths: usize,
    ) -> Result<Option<OLineHistory>> {
        if start == 0 || end < start {
            bail!("bad range {start}..={end}");
        }
        let out = self.git(
            &[],
            os(&["rev-list", "--parents", "--stdin", "--end-of-options"]),
            Some(&stdin_ids(&[tip], self.algo)?),
        )?;
        let mut parents: std::collections::HashMap<String, Vec<String>> = Default::default();
        for line in String::from_utf8(out)?.lines() {
            let mut f = line.split(' ').map(str::to_owned);
            let id = f.next().ok_or_else(|| anyhow!("empty rev-list line"))?;
            parents.insert(id, f.collect());
        }
        // Every path from the tip, as its (merge, chosen parent) choices.
        let mut paths: Vec<Vec<(String, String)>> = Vec::new();
        let mut stack: Vec<(String, Vec<(String, String)>)> = vec![(tip.to_owned(), Vec::new())];
        while let Some((mut at, mut chosen)) = stack.pop() {
            loop {
                let ps = parents
                    .get(&at)
                    .ok_or_else(|| anyhow!("commit outside the walk"))?;
                match ps.len() {
                    0 => break,
                    1 => at = ps[0].clone(),
                    _ => {
                        for p in &ps[1..] {
                            let mut c = chosen.clone();
                            c.push((at.clone(), p.clone()));
                            stack.push((p.clone(), c));
                        }
                        chosen.push((at.clone(), ps[0].clone()));
                        at = ps[0].clone();
                    }
                }
            }
            paths.push(chosen);
            if paths.len() > max_paths {
                return Ok(None);
            }
        }
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let graft = std::env::temp_dir().join(format!(
            "lanternfish-o6-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut res = OLineHistory::default();
        let mut touched: BTreeSet<(String, String)> = BTreeSet::new();
        let run = (|| -> Result<()> {
            for p in &paths {
                let mut g = String::new();
                for (m, c) in p {
                    g.push_str(&format!("{m} {c}\n"));
                }
                std::fs::write(&graft, g)?;
                let choice: std::collections::HashMap<&str, &str> =
                    p.iter().map(|(m, c)| (m.as_str(), c.as_str())).collect();
                for (id, _, ranges) in self.line_log_grafted(Some(&graft), tip, path, start, end)? {
                    match choice.get(id.as_str()) {
                        Some(c) => {
                            touched.insert((id.clone(), (*c).to_owned()));
                        }
                        None => {
                            res.ranges.entry(id.clone()).or_default().extend(ranges);
                            res.commits.insert(id);
                        }
                    }
                }
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(&graft);
        run?;
        for (m, ps) in &parents {
            if ps.len() > 1 && ps.iter().all(|p| touched.contains(&(m.clone(), p.clone()))) {
                res.merges_changed.insert(m.clone());
            }
        }
        Ok(Some(res))
    }

    /// The `-U0` hunks of `path` from `parent` to `child`, aligned as
    /// `log -L` aligns them ([`LINE_LOG_DIFF`], not the product's
    /// `diff.algorithm`/`diff.indentHeuristic`); `None` when the file is
    /// absent in `parent` (every line is new).
    fn hunks(&self, parent: &str, child: &str, path: &[u8]) -> Result<Option<Vec<Hunk>>> {
        check_id(parent, self.algo)?;
        check_id(child, self.algo)?;
        let mut a = os(&[
            "diff-tree",
            "-p",
            "-U0",
            LINE_LOG_DIFF[0],
            LINE_LOG_DIFF[1],
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--full-index",
            parent,
            child,
            "--",
        ]);
        a.push(OsString::from_vec(path.to_vec()));
        let out = self.git(&[], a, None)?;
        let mut hunks = Vec::new();
        for line in out.split(|&b| b == b'\n') {
            if line.starts_with(b"new file mode") {
                return Ok(None);
            }
            if line.starts_with(b"Binary files ") {
                bail!("binary diff in a line-history fixture");
            }
            if line.starts_with(b"@@ -") {
                hunks.push(parse_hunk(line)?);
            }
        }
        Ok(Some(hunks))
    }
}

/// A `@@ -a[,b] +c[,d] @@` line.
fn parse_hunk(line: &[u8]) -> Result<Hunk> {
    let h = line.strip_prefix(b"@@ -").context("hunk header")?;
    let end = h.windows(3).position(|w| w == b" @@");
    let h = std::str::from_utf8(&h[..end.context("hunk header")?])?;
    let (old, new) = h.split_once(" +").context("hunk header")?;
    let pair = |s: &str| -> Result<(u32, u32)> {
        Ok(match s.split_once(',') {
            Some((a, b)) => (a.parse()?, b.parse()?),
            None => (s.parse()?, 1),
        })
    };
    let ((old_start, old_len), (new_start, new_len)) = (pair(old)?, pair(new)?);
    Ok(Hunk {
        old_start,
        old_len,
        new_start,
        new_len,
    })
}

/// The runs of consecutive lines in `set` that a hunk touches, each with
/// the lines it maps to. Without hunks (a root, or a parent that lacks the
/// file) every run is new.
fn run_ranges(set: &BTreeSet<u32>, hunks: Option<&[Hunk]>) -> Result<BTreeSet<ORange>> {
    let mut runs: Vec<BTreeSet<u32>> = Vec::new();
    for &n in set {
        match runs.last_mut().filter(|r| r.last() == Some(&(n - 1))) {
            Some(r) => drop(r.insert(n)),
            None => runs.push(BTreeSet::from([n])),
        }
    }
    let mut out = BTreeSet::new();
    for run in runs {
        let (touched, old) = match hunks {
            None => (true, BTreeSet::new()),
            Some(h) => map_lines(&run, h),
        };
        if !touched {
            continue;
        }
        let span = |s: &BTreeSet<u32>| -> Result<(u32, u32)> {
            let (Some(a), Some(b)) = (s.first(), s.last()) else {
                return Ok((0, 0));
            };
            if (b - a + 1) as usize != s.len() {
                bail!("a run of lines maps to more than one run");
            }
            Ok((*a, b - a + 1))
        };
        let ((old_start, old_len), (new_start, new_len)) = (span(&old)?, span(&run)?);
        out.insert(ORange {
            old_start,
            old_len,
            new_start,
            new_len,
        });
    }
    Ok(out)
}

/// Map a set of lines of the new side back through `-U0` hunks: whether a
/// hunk touched it, and the old side's lines. `-U0` positions a pure
/// insertion (`old_len` 0) after old line `old_start`, and a pure deletion
/// (`new_len` 0) after new line `new_start`.
fn map_lines(set: &BTreeSet<u32>, hunks: &[Hunk]) -> (bool, BTreeSet<u32>) {
    let mut touched = false;
    let mut out = BTreeSet::new();
    for h in hunks {
        let hit = if h.new_len == 0 {
            set.contains(&h.new_start) && set.contains(&(h.new_start + 1))
        } else {
            set.range(h.new_start..h.new_start + h.new_len)
                .next()
                .is_some()
        };
        if hit {
            touched = true;
            out.extend(h.old_start..h.old_start + h.old_len);
        }
    }
    'line: for &n in set {
        // Old line = new line less the net growth of every hunk before it.
        let mut delta: i64 = 0;
        for h in hunks {
            let new_end = if h.new_len == 0 {
                h.new_start + 1
            } else {
                h.new_start + h.new_len
            };
            if h.new_len > 0 && (h.new_start..new_end).contains(&n) {
                continue 'line;
            }
            if new_end <= n {
                delta += i64::from(h.new_len) - i64::from(h.old_len);
            }
        }
        let old = i64::from(n) - delta;
        out.insert(u32::try_from(old).unwrap_or(0));
    }
    (touched, out)
}

fn os(a: &[&str]) -> Vec<OsString> {
    a.iter().map(OsString::from).collect()
}

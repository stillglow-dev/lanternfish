//! The history walker (`design/history.md` §2 and §10, slice S1).
//!
//! Every read of a mirror's history goes through [`HistoryWalker`]. It
//! exposes no tool; the server's history tools (S2 to S5) are built on it.
//! The rules it enforces, each tested in `tests/history_walker.rs`:
//!
//! - **H1, visible tips by id only.** A walk starts from commit ids the
//!   caller took from its pinned snapshot's visible tips, never from a ref
//!   name. Ids are validated ([`Oid`]) and reach `rev-list`, `log` and
//!   `diff-tree` on standard input after `--stdin --end-of-options`; `blame`
//!   and `ls-tree` take their one id as a validated argument. An empty id
//!   set returns an empty answer and spawns no git at all: `git log
//!   --stdin` with empty input walks `HEAD`, which may be hidden. Git 2.56.1
//!   also reads pseudo-options such as `--all` from `--stdin` even after
//!   `--end-of-options` (verified 2026-12-07), so the guard re-checks that
//!   every standard-input line is a bare object id.
//! - **H2, no ref-naming flags.** [`check_history_args`] runs on every
//!   spawn: an allowlist of subcommands and a denylist of the flags and
//!   format placeholders that name refs or leave the ancestry.
//! - **H9, fixed configuration.** [`history_command`] adds
//!   [`fixed_config`]'s `-c` options, `--literal-pathspecs` and
//!   `GIT_GRAFT_FILE` (a path that cannot exist) on top of
//!   [`crate::git::git_cmd`]'s hardening (no system or global config,
//!   `GIT_NO_REPLACE_OBJECTS=1`, no optional locks). The oracle
//!   (`lanternfish_oracle::history`) uses the same function.
//! - **Shallow mirrors** are refused with [`HistoryError::Unavailable`]
//!   before any walk (the first spawn of every walker is the probe).
//! - **Bounded, killed, reaped.** Every spawn has the walker's deadline and
//!   an output byte cap; past either, the child is killed with
//!   [`std::process::Child::kill`] (never a `kill` binary) and reaped, and
//!   the call fails with a fixed error. Output is never returned in part.
//! - **Git's stderr never reaches an answer.** Every failure is one of
//!   [`HistoryError`]'s fixed texts, which name no repository, ref, path or
//!   id; stderr (bounded) goes only to the operator log sink
//!   ([`HistoryWalker::with_diag`]).
//! - **Read-only.** No lock is taken and nothing is written to the mirror;
//!   a commit-graph is used when present and never required (the walker
//!   never sets `core.commitGraph`).
//!
//! Reachability is the only visibility criterion: every id the walker
//! returns comes from a walk that started at the caller's tips, and
//! [`HistoryWalker::usable`] answers p5-server §4.3(b) with one
//! `merge-base` per tip. Object existence is never asked on its own.

mod lines;
pub mod spill;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::blob::HashAlgo;
use crate::git::child::{self, ChildLimits};
use crate::git::{TreeEntry, git_binary, git_cmd_at, parse_ls_tree};
use crate::skip::EntryMode;

/// The empty tree's id in a SHA-1 repository.
pub const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// The empty tree's id in a SHA-256 repository.
pub const EMPTY_TREE_SHA256: &str =
    "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

/// `GIT_GRAFT_FILE`: set on every hardened git process by
/// [`crate::git::scrub_env`] (H9, I-L1; R89), re-exported here for the
/// history walker's tests and callers.
pub use crate::git::GRAFT_FILE;

/// How much of a failing command's stderr is kept for the operator log.
const STDERR_KEEP: usize = 4096;

/// The empty tree's id for `algo`.
pub fn empty_tree(algo: HashAlgo) -> &'static str {
    match algo {
        HashAlgo::Sha1 => EMPTY_TREE_SHA1,
        HashAlgo::Sha256 => EMPTY_TREE_SHA256,
    }
}

/// H9's fixed `-c` options for a repository of `algo`, in order. From
/// `log.follow` on they are stricter than H9 lists (recorded in
/// `status/history.md`): a repository's own config may not turn on
/// rename following or decorations (S1), warn about a ref named like a
/// full hex id (L1), change blame's root boundary, the diff algorithm or
/// its indent heuristic (both change blame's answer), root diffs, colour,
/// the output encoding, name an attributes file, or lower the size past
/// which a patch calls a file binary (L2; git's default, 512m). `info/attributes`
/// cannot be turned off by `-c`; [`HistoryWalker`] refuses a mirror that
/// has one.
pub fn fixed_config(algo: HashAlgo) -> Vec<String> {
    vec![
        "mailmap.blob=".to_owned(),
        "mailmap.file=".to_owned(),
        "log.mailmap=false".to_owned(),
        "log.showSignature=false".to_owned(),
        "diff.renames=false".to_owned(),
        "blame.ignoreRevsFile=".to_owned(),
        format!("attr.tree={}", empty_tree(algo)),
        "commitGraph.changedPathsVersion=2".to_owned(),
        "log.follow=false".to_owned(),
        "log.decorate=false".to_owned(),
        "core.warnAmbiguousRefs=false".to_owned(),
        "blame.showRoot=false".to_owned(),
        "diff.algorithm=myers".to_owned(),
        "diff.indentHeuristic=true".to_owned(),
        "log.showRoot=true".to_owned(),
        "color.ui=never".to_owned(),
        "i18n.logOutputEncoding=UTF-8".to_owned(),
        "core.attributesFile=/dev/null".to_owned(),
        "core.bigFileThreshold=512m".to_owned(),
    ]
}

/// A git command for history reads of the bare repository `git_dir`:
/// [`git_cmd_at`]'s hardening (which sets `GIT_GRAFT_FILE`, H9), then
/// [`fixed_config`], `--literal-pathspecs` and `GIT_NO_LAZY_FETCH=1` (L-c: a promisor mirror
/// never fetches a missing object over the network, which would also write
/// to the mirror). The subcommand and its arguments come next. The walker
/// and the oracle both build their commands here.
pub fn history_command(git: &Path, git_dir: &Path, algo: HashAlgo) -> Command {
    let mut cmd = git_cmd_at(git, git_dir);
    for c in fixed_config(algo) {
        cmd.arg("-c").arg(c);
    }
    cmd.arg("--literal-pathspecs");
    cmd.env("GIT_NO_LAZY_FETCH", "1");
    cmd
}

/// The probe's config listing (L-c): every key git reads, names only.
const CONFIG_PROBE: &[&str] = &["config", "--list", "--name-only", "-z"];

/// Whether `log -L` may be short at merges (R123, audit F2): see
/// [`HistoryWalker::merge_sides`], and [`LineWalk::merge_sides`] for whether
/// a finished line walk still is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeSides {
    /// No merge can have hidden a commit that changed the file.
    None,
    /// At most this many commits that changed the file may be missing.
    AtMost(u64),
    /// Some may be missing; how many is not known.
    Unknown,
}

/// A failed history read. Each variant's text is fixed: it names no
/// repository, ref, path or id, and never carries git's stderr (H9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HistoryError {
    /// The mirror is missing (it is re-created by two renames, so it can
    /// be absent for an instant), git could not be spawned, or git was
    /// killed by a signal. Retryable.
    Transient,
    /// The repository's history cannot be served: a shallow mirror, a
    /// commit object reported missing, git exiting non-zero while the
    /// mirror is there (a missing object, a broken pack), a non-empty
    /// `info/attributes`, or output that does not parse
    /// (`history_unavailable`).
    Unavailable,
    /// The call's deadline passed; the git process was killed and reaped.
    Deadline,
    /// A git command's output passed the byte cap and it was killed and
    /// reaped, or it reached its memory limit.
    OutputCap,
    /// An argument is malformed: an id that is not full lowercase hex of
    /// the repository's hash, an empty or NUL-bearing path, a bad range.
    Invalid,
    /// The path is not a file at that commit.
    NotFound,
    /// The H1 or H2 guard refused a command the walker built. A bug, never
    /// an answer: the command did not run.
    Refused,
}

impl HistoryError {
    /// The fixed text.
    pub fn as_str(self) -> &'static str {
        match self {
            HistoryError::Transient => "history is temporarily unavailable; try again",
            HistoryError::Unavailable => "history is not available for this repository",
            HistoryError::Deadline => "the history read did not finish before its deadline",
            HistoryError::OutputCap => "the history read passed its output bound",
            HistoryError::Invalid => "invalid history argument",
            HistoryError::NotFound => "no such file at that commit",
            HistoryError::Refused => "history request refused",
        }
    }
}

impl fmt::Display for HistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for HistoryError {}

/// Result of a history read.
pub type HResult<T> = std::result::Result<T, HistoryError>;

/// A full lowercase hex object id (40 or 64 digits). The only form in
/// which an id reaches git: it can never be read as an option, a ref name
/// or an abbreviation (prefix expansion would be an existence oracle).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid(String);

impl Oid {
    /// Parse `s`: exactly 40 or 64 characters of `0-9a-f`.
    pub fn parse(s: &str) -> HResult<Oid> {
        if is_full_hex(s.as_bytes()) {
            Ok(Oid(s.to_owned()))
        } else {
            Err(HistoryError::Invalid)
        }
    }

    /// The hex text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn from_bytes(b: &[u8]) -> Option<Oid> {
        is_full_hex(b).then(|| Oid(String::from_utf8_lossy(b).into_owned()))
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_full_hex(b: &[u8]) -> bool {
    (b.len() == 40 || b.len() == 64) && b.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// Bounds on every git process a walker starts.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// No git process runs past this instant; one still running is killed.
    pub deadline: Instant,
    /// Most bytes one command may write to stdout; past it, killed.
    pub max_output_bytes: u64,
}

impl Limits {
    /// A deadline `timeout` from now and `max_output_bytes`.
    pub fn new(timeout: Duration, max_output_bytes: u64) -> Limits {
        Limits {
            deadline: Instant::now() + timeout,
            max_output_bytes,
        }
    }
}

/// A test seam: called just before every spawn with the subcommand and its
/// arguments (without the fixed prefix) and the bytes written to stdin.
/// Leak tests use it to count spawns and record what reached git.
pub trait SpawnHook: Send + Sync {
    /// About to spawn git with `args` and `stdin`.
    fn before_spawn(&self, args: &[OsString], stdin: &[u8]);
}

/// The operator log sink: gets a failing command's subcommand, exit status
/// and bounded stderr. Never part of an answer.
pub type DiagSink = Arc<dyn Fn(&str) + Send + Sync>;

/// A commit in a walk: committer time, id and parents (`rev-list
/// --timestamp --parents`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitKey {
    /// Committer time, seconds since the epoch.
    pub time: i64,
    /// The commit.
    pub id: Oid,
    /// Its parents, in order.
    pub parents: Vec<Oid>,
}

impl CommitKey {
    /// More than one parent: a merge has no diff (LD-H3).
    pub fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }
}

/// Sort keys as §3.1 orders commits: committer time descending, then id
/// ascending. Total even when dates are skewed.
pub fn sort_history_order(keys: &mut [CommitKey]) {
    keys.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| a.id.cmp(&b.id)));
}

/// One changed path of a non-merge commit (`diff-tree -r --no-renames`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Old mode (`000000` when added).
    pub old_mode: String,
    /// New mode (`000000` when deleted).
    pub new_mode: String,
    /// Old blob (all zeros when added).
    pub old_oid: String,
    /// New blob (all zeros when deleted).
    pub new_oid: String,
    /// `A`, `D`, `M` or `T`.
    pub status: u8,
    /// Raw path bytes.
    pub path: Vec<u8>,
}

/// The changed paths of one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitChanges {
    /// The commit.
    pub commit: Oid,
    /// Its changed paths, in git's (tree) order.
    pub changes: Vec<FileChange>,
}

/// An identity line of a commit, as recorded (no mailmap, H5), in the
/// canonical text form ([`decode_text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    /// Name.
    pub name: String,
    /// Email, without the angle brackets.
    pub email: String,
    /// Seconds since the epoch.
    pub time: i64,
    /// Time zone as recorded, e.g. `-0600`.
    pub tz: String,
}

/// A commit's metadata, parsed from the raw object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitMeta {
    /// Root tree.
    pub tree: Oid,
    /// Parents in order (the object's own; grafts and replace refs are off).
    pub parents: Vec<Oid>,
    /// Author.
    pub author: Ident,
    /// Committer.
    pub committer: Ident,
    /// The `encoding` header as recorded, if any (the identities and the
    /// message are already decoded by it).
    pub encoding: Option<Vec<u8>>,
    /// The message (every byte after the header's blank line), decoded.
    pub message: String,
}

impl CommitMeta {
    /// The subject, as git's `%s` and blame's `summary` give it: the first
    /// paragraph (after leading blank lines), its lines' trailing
    /// whitespace dropped, joined by one space.
    pub fn subject(&self) -> String {
        subject_of(&self.message)
    }
}

/// The subject of `message`, as [`CommitMeta::subject`] gives it.
pub fn subject_of(message: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in message.lines() {
        let l = line.trim_end();
        if l.is_empty() {
            if out.is_empty() {
                continue;
            }
            break;
        }
        out.push(l);
    }
    out.join(" ")
}

/// The canonical text form of commit metadata (L5): the one place commit
/// bytes become text, for identities and messages alike, in
/// [`HistoryWalker::commits`] and [`HistoryWalker::blame`]. The
/// `encoding` header (ASCII case ignored, surrounding spaces trimmed)
/// picks the decoder:
/// - `ISO-8859-1`, `ISO8859-1`, `ISO_8859-1`, `latin1`, `latin-1`, `l1`:
///   byte `0xNN` is U+00NN;
/// - anything else, or no header (git's default): UTF-8, where every
///   byte that is not part of a valid UTF-8 sequence is decoded alone as
///   ISO-8859-1 (byte `0xNN` is U+00NN).
///
/// Total and deterministic: every byte maps to text, none is dropped or
/// replaced by U+FFFD, and the same commit always gives the same text.
/// Not injective: the lone byte `0xE9` and the UTF-8 pair `C3 A9` both
/// give `é`, so a search over this form can match more commits than a
/// byte search, never fewer (the fail-closed direction for redaction).
pub fn decode_text(bytes: &[u8], encoding: Option<&[u8]>) -> String {
    let latin1 = encoding.is_some_and(|e| {
        let e = String::from_utf8_lossy(e).trim().to_ascii_lowercase();
        matches!(
            e.as_str(),
            "iso-8859-1" | "iso8859-1" | "iso_8859-1" | "latin1" | "latin-1" | "l1"
        )
    });
    if latin1 {
        return bytes.iter().map(|&b| char::from(b)).collect();
    }
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|&b| char::from(b)));
    }
    out
}

/// What H5 serves in place of an email-shaped name or trailer value.
pub const REDACTED: &str = "(redacted)";

/// H5's at sign (`design/history.md` §2.3): U+0040, U+FE6B, U+FF20 (the
/// characters whose NFKC form contains `@`) and U+E0040 (the tag
/// character). Widening this set can only redact more.
pub const AT_SIGNS: [char; 4] = ['@', '\u{fe6b}', '\u{ff20}', '\u{e0040}'];

/// Whether `s` (canonical text, [`decode_text`]) contains an at sign.
pub fn has_at_sign(s: &str) -> bool {
    s.contains(AT_SIGNS)
}

/// An identity under `show_emails = false` (H5): the email is the empty
/// string, and a name that contains an at sign is [`REDACTED`].
pub fn redact_ident(i: &Ident) -> Ident {
    Ident {
        name: if has_at_sign(&i.name) {
            REDACTED.to_owned()
        } else {
            i.name.clone()
        },
        email: String::new(),
        time: i.time,
        tz: i.tz.clone(),
    }
}

/// One line of message text under `show_emails = false` (H5). Any
/// trailer-shaped line, `^\s*[A-Za-z0-9-]+\s*:` (any whitespace around
/// the token and none required after the colon, as git accepts
/// `Signed-off-by:bob@x` and `Signed-off-by : A <a@b>`), keeps its token
/// and name: every `<…>` part of the value is dropped (an unclosed `<`
/// drops the rest), and a value that still holds an at sign is
/// [`REDACTED`]. A trailer-shaped line with neither a `<` nor an at sign
/// is returned as written, and so is every other line (message content:
/// `content_search` governs it). Fails closed: a body line such as
/// `mailto:a@b` is trailer-shaped and is redacted too.
pub fn redact_trailer_line(line: &str) -> String {
    let t = line.trim_start();
    let Some(colon) = t.find(':') else {
        return line.to_owned();
    };
    let head = &t[..colon];
    let token = head.trim_end();
    let is_token = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !is_token {
        return line.to_owned();
    }
    let value = &t[colon + 1..];
    if !value.contains('<') && !has_at_sign(value) {
        return line.to_owned();
    }
    let mut kept = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(open) = rest.find('<') {
        kept.push_str(&rest[..open]);
        match rest[open..].find('>') {
            Some(close) => rest = &rest[open + close + 1..],
            None => {
                // An unclosed `<`: everything after it is dropped.
                rest = "";
            }
        }
    }
    kept.push_str(rest);
    let kept = kept.trim();
    if has_at_sign(kept) {
        format!("{token}: {REDACTED}")
    } else {
        format!("{token}: {kept}").trim_end().to_owned()
    }
}

/// Message text under `show_emails = false`: [`redact_trailer_line`] on
/// every line, line endings kept.
pub fn redact_message(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|l| {
            let (body, nl) = match l.strip_suffix('\n') {
                Some(b) => (b, "\n"),
                None => (l, ""),
            };
            format!("{}{nl}", redact_trailer_line(body))
        })
        .collect()
}

/// A commit's metadata, or `None` when the object does not parse (left out
/// of a page and counted as `history_unavailable`, never shown in part).
pub type MaybeMeta = (Oid, Option<CommitMeta>);

/// One line of a blame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameLine {
    /// The commit that last changed the line.
    pub commit: Oid,
    /// Line number in that commit's version of the file, 1-based.
    pub orig_line: u32,
    /// Line number in the blamed version, 1-based.
    pub final_line: u32,
    /// The file's path in that commit, shared by the commit's lines: git
    /// names it once, and nothing bounds its length.
    pub orig_path: Arc<[u8]>,
    /// The line's bytes, without its newline.
    pub text: Vec<u8>,
}

/// The commits a walk from visible tips reached: the only ids
/// [`HistoryWalker::commits`] and [`HistoryWalker::changed_paths`] accept
/// (M1). Only [`HistoryWalker::enumerate`] makes one (L-a): its fields are
/// private and it is bound to the walk that made it, that is to one
/// walker (a process-unique number) and to the mirror directory's identity
/// (device and inode) when the walk ran. A set passed to another walker is
/// [`HistoryError::Refused`] before any spawn; one whose mirror has since
/// been replaced (the two-rename re-creation) is
/// [`HistoryError::Transient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reachable {
    ids: std::collections::HashSet<Oid>,
    walker: u64,
    mirror: Option<MirrorId>,
}

impl Reachable {
    /// Whether the walk reached `id`.
    pub fn contains(&self, id: &Oid) -> bool {
        self.ids.contains(id)
    }

    /// How many commits.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// No commits.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

/// [`HistoryWalker::enumerate`]'s answer: the commits in §3.1's order and
/// the [`Reachable`] set of the same walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enumeration {
    keys: Vec<CommitKey>,
    reachable: Reachable,
}

impl Enumeration {
    /// The commits, in §3.1's order.
    pub fn keys(&self) -> &[CommitKey] {
        &self.keys
    }

    /// The walk's reachable set.
    pub fn reachable(&self) -> &Reachable {
        &self.reachable
    }

    /// The commits and the set.
    pub fn into_parts(self) -> (Vec<CommitKey>, Reachable) {
        (self.keys, self.reachable)
    }

    /// The commits.
    pub fn into_keys(self) -> Vec<CommitKey> {
        self.keys
    }

    /// How many commits.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// No commits.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// A commit [`HistoryWalker::usable_commit`] proved usable (p5-server
/// §4.3(b): itself a commit, never peeled, reachable from a visible tip
/// it was given), or a parent of one ([`HistoryWalker::commit_meta`]).
/// Bound to the walker that proved it, like [`Reachable`] (L-a): another
/// walker refuses it before any spawn. No public constructor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usable {
    id: Oid,
    walker: u64,
    mirror: Option<MirrorId>,
}

impl Usable {
    /// The commit id.
    pub fn id(&self) -> &Oid {
        &self.id
    }

    /// Whether `w` is the walker that made the proof.
    pub fn same_walker(&self, w: &HistoryWalker) -> bool {
        self.walker == w.id
    }
}

/// Process-unique walker numbers, from 1 (L-a).
static NEXT_WALKER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// What blame says about one commit. The identities and the summary come
/// from the commit object through [`HistoryWalker::commits`], in the one
/// canonical text form ([`decode_text`]), not from git's re-encoded
/// porcelain fields; `boundary` and `previous` come from the porcelain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameCommit {
    /// Author.
    pub author: Ident,
    /// Committer.
    pub committer: Ident,
    /// [`CommitMeta::subject`].
    pub summary: String,
    /// The whole message, canonical ([`CommitMeta::message`]): a redacting
    /// reader derives its summary from [`redact_message`] of this, never
    /// from `summary` (a trailer joined into a subject line is no longer a
    /// trailer line).
    pub message: String,
    /// `boundary`: the commit has no parent in the walk (a root).
    pub boundary: bool,
    /// `previous`: the parent commit and the path there.
    pub previous: Option<(Oid, Vec<u8>)>,
}

/// `blame --porcelain`, parsed: the lines, and per commit `boundary` and
/// `previous` (its metadata fields are not used: see [`BlameCommit`]).
#[derive(Default)]
struct Porcelain {
    lines: Vec<BlameLine>,
    commits: BTreeMap<Oid, PorcelainCommit>,
}

/// `boundary`, `previous`.
type PorcelainCommit = (bool, Option<(Oid, Vec<u8>)>);

/// A blame (`blame --porcelain`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Blame {
    /// Lines in order of `final_line`.
    pub lines: Vec<BlameLine>,
    /// Each commit named by a line.
    pub commits: BTreeMap<Oid, BlameCommit>,
}

/// A hunk header's ranges (`@@ -old_start,old_len +new_start,new_len @@`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    /// First old line (0 with `old_len` 0 when the lines were added).
    pub old_start: u32,
    /// Old line count.
    pub old_len: u32,
    /// First new line.
    pub new_start: u32,
    /// New line count.
    pub new_len: u32,
}

/// One commit of a line history (`log -L --no-renames`): which line ranges
/// changed, before and after. No patch text is kept (N-L2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineHistoryRow {
    /// The commit.
    pub commit: Oid,
    /// Its hunk ranges.
    pub ranges: Vec<LineRange>,
    /// Git emitted a binary difference summary instead of line ranges.
    pub binary_patch: bool,
    /// Its metadata in the canonical form ([`decode_text`]), read after
    /// the row passed the ancestry check; `None` when the object does not
    /// parse (left out of a page and counted, never shown in part).
    pub meta: Option<CommitMeta>,
}

/// A single line walk: `log -L`'s rows in its order, then the rows it
/// skipped at merges, children before parents. Its private origin binds
/// saved coordinates to the mirror in which ancestry was checked.
#[derive(Debug)]
pub struct LineWalk {
    rows: Vec<LineHistoryRow>,
    page_len: usize,
    mirror: Option<MirrorId>,
    walker: u64,
    sides: Option<MergeSides>,
}

impl LineWalk {
    /// Whether rows may be missing at merges: [`MergeSides::None`] when
    /// the answer is complete (no merge could hide a change, or the walk
    /// over every parent ran and added what `log -L` skipped); otherwise
    /// what [`HistoryWalker::merge_sides`] found, and `None` when that
    /// check itself failed (a deadline, say), disclosed with no count.
    pub fn merge_sides(&self) -> Option<MergeSides> {
        self.sides
    }

    /// The initial page with its commit metadata read from the mirror.
    pub fn first_page(&self) -> &[LineHistoryRow] {
        &self.rows[..self.page_len]
    }

    /// Total number of verified commits.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether Git returned an empty history.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// The subcommands history may run (H2 is an allowlist).
const ALLOWED_SUBCOMMANDS: &[&str] = &[
    "rev-list",
    "log",
    "diff-tree",
    "cat-file",
    "blame",
    "ls-tree",
    "rev-parse",
    "merge-base",
    "config",
];

/// Subcommands that walk revisions: their ids come only on stdin, after
/// `--stdin --end-of-options`, and never from an empty stdin (H1).
const STDIN_WALKERS: &[&str] = &["rev-list", "log", "diff-tree"];

/// Flags that name refs, read reflogs, notes or signatures, or leave the
/// ancestry (H2, §2.1 case 4). Exact matches.
const DENIED_FLAGS: &[&str] = &[
    "--all",
    "--branches",
    "--tags",
    "--remotes",
    "--reflog",
    "--walk-reflogs",
    "-g",
    "--source",
    "--decorate",
    "--simplify-by-decoration",
    "--clear-decorations",
    "--show-signature",
    "--notes",
    "--show-notes",
    "--standard-notes",
    "--bisect",
    "--indexed-objects",
    "--alternate-refs",
    "--use-mailmap",
    "--mailmap",
    "--follow",
    "--contents",
    "--textconv",
    "--ext-diff",
    "--find-renames",
    "--find-copies",
    "--find-copies-harder",
    "--batch-all-objects",
    "--all-match",
];

/// Prefixes that are denied (option forms with values, `-C`/`-M` with a
/// score).
const DENIED_PREFIXES: &[&str] = &[
    "--branches=",
    "--tags=",
    "--remotes=",
    "--glob=",
    "--exclude=",
    "--exclude-hidden=",
    "--decorate=",
    "--decorate-refs",
    "--notes=",
    "--show-notes=",
    "--contents=",
    "--ignore-rev",
    "--find-renames=",
    "--find-copies=",
    "--use-mailmap=",
    "-C",
    "-M",
];

/// Format placeholders that name refs, signatures, notes or reflogs.
const DENIED_PLACEHOLDERS: &[&str] = &[
    "%d",
    "%D",
    "%G",
    "%S",
    "%N",
    "%g",
    "%(describe",
    "%(decorate",
];

/// The H2 (and H1 shape) guard over a history command's subcommand and
/// arguments (`args[0]` is the subcommand; [`history_command`]'s fixed
/// prefix is not included). Run on every spawn.
pub fn check_history_args(args: &[OsString]) -> HResult<()> {
    let refuse = Err(HistoryError::Refused);
    let Some(sub) = args.first().and_then(|s| s.to_str()) else {
        return refuse;
    };
    if !ALLOWED_SUBCOMMANDS.contains(&sub) {
        return refuse;
    }
    let rest = &args[1..];
    let dashdash = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
    let opts = &rest[..dashdash];
    if sub == "config" {
        // Only the probe's listing (L-c).
        return if args.len() == CONFIG_PROBE.len()
            && args.iter().zip(CONFIG_PROBE).all(|(a, b)| a == *b)
        {
            Ok(())
        } else {
            refuse
        };
    }
    if sub == "rev-parse" {
        const PROBE: &[&str] = &[
            "--is-bare-repository",
            "--is-shallow-repository",
            "--show-object-format",
        ];
        return if dashdash == rest.len()
            && opts
                .iter()
                .all(|a| a.to_str().is_some_and(|a| PROBE.contains(&a)))
        {
            Ok(())
        } else {
            refuse
        };
    }
    let mut positional = 0usize;
    let mut i = 0usize;
    while i < opts.len() {
        let a = &opts[i];
        let bytes = a.as_bytes();
        // `-L<s>,<e>:<path>`: its path may be any bytes; only `log` takes it.
        if sub == "log" && bytes.starts_with(b"-L") {
            i += 1;
            continue;
        }
        let Some(s) = a.to_str() else {
            return refuse;
        };
        if s == "-L" && sub == "blame" {
            // The next argument is `<s>,<e>`, digits and one comma.
            let ok = opts.get(i + 1).and_then(|r| r.to_str()).is_some_and(|r| {
                r.split_once(',').is_some_and(|(x, y)| {
                    !x.is_empty()
                        && !y.is_empty()
                        && x.bytes().all(|c| c.is_ascii_digit())
                        && y.bytes().all(|c| c.is_ascii_digit())
                })
            });
            if !ok {
                return refuse;
            }
            i += 2;
            continue;
        }
        if s == "-c"
            || DENIED_FLAGS.contains(&s)
            || DENIED_PREFIXES.iter().any(|p| s.starts_with(p))
        {
            return refuse;
        }
        if (s.starts_with("--format=") || s.starts_with("--pretty="))
            && DENIED_PLACEHOLDERS.iter().any(|p| s.contains(p))
        {
            return refuse;
        }
        if s == "--pretty" || s == "--oneline" || s.starts_with("--pretty=") {
            // Only explicit `--format=` strings are allowed: a named
            // pretty format can carry decorations or notes.
            return refuse;
        }
        if !s.starts_with('-') {
            // A positional argument: only a full hex id, and only where a
            // command takes its ids as arguments.
            if !is_full_hex(s.as_bytes()) || STDIN_WALKERS.contains(&sub) || sub == "cat-file" {
                return refuse;
            }
            positional += 1;
        }
        i += 1;
    }
    let has = |f: &str| opts.iter().any(|a| a == f);
    if STDIN_WALKERS.contains(&sub) {
        // Ids only on stdin, and `--end-of-options` right after `--stdin`,
        // last among the options.
        let n = opts.len();
        if n < 2 || opts[n - 2] != "--stdin" || opts[n - 1] != "--end-of-options" {
            return refuse;
        }
    }
    let want_positional = match sub {
        "blame" | "ls-tree" => 1,
        "merge-base" => 2,
        _ => 0,
    };
    if positional != want_positional {
        return refuse;
    }
    if sub == "merge-base" && !has("--is-ancestor") {
        return refuse;
    }
    if sub == "cat-file"
        && !(opts.len() == 1 && (opts[0] == "--batch" || opts[0] == "--batch-check"))
    {
        return refuse;
    }
    if dashdash < rest.len() {
        // Paths after `--`: at most one, non-empty, no NUL.
        let paths = &rest[dashdash + 1..];
        if paths.len() != 1 || paths[0].is_empty() || paths[0].as_bytes().contains(&0) {
            return refuse;
        }
    }
    Ok(())
}

/// Every standard-input line must be a bare full hex id (H1): git reads
/// pseudo-options such as `--all` from `--stdin`. For `rev-list` alone a
/// line may also be `^` and a full hex id (the tip of the bounded ancestry
/// check, L-d); for `diff-tree` alone, two full hex ids and one space
/// between them (a commit and the parent to diff it against, both from a
/// walk of the tip). At least one line must be a positive id. A negative id
/// only takes commits out of a walk's output, never adds any.
fn check_stdin(sub: &str, stdin: &[u8]) -> HResult<()> {
    if stdin.is_empty() || stdin.last() != Some(&b'\n') {
        return Err(HistoryError::Refused);
    }
    let mut positive = false;
    for line in stdin[..stdin.len() - 1].split(|&b| b == b'\n') {
        let pair = || {
            line.iter()
                .position(|&b| b == b' ')
                .is_some_and(|i| is_full_hex(&line[..i]) && is_full_hex(&line[i + 1..]))
        };
        if is_full_hex(line) || (sub == "diff-tree" && pair()) {
            positive = true;
        } else if !(sub == "rev-list" && line.strip_prefix(b"^").is_some_and(is_full_hex)) {
            return Err(HistoryError::Refused);
        }
    }
    if positive {
        Ok(())
    } else {
        Err(HistoryError::Refused)
    }
}

fn ids_stdin<'a>(ids: impl IntoIterator<Item = &'a Oid>) -> Vec<u8> {
    let mut s = Vec::new();
    for id in ids {
        s.extend_from_slice(id.as_str().as_bytes());
        s.push(b'\n');
    }
    s
}

fn path_ok(path: &[u8]) -> bool {
    !path.is_empty()
        && !path.contains(&0)
        && !path.starts_with(b"/")
        && !path.ends_with(b"/")
        && !path.contains(&b'\n')
}

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    /// The mirror directory's identity just before the spawn.
    mirror: MirrorId,
}

/// A directory's identity (device, inode): a mirror re-created by renames
/// has a new one.
type MirrorId = (u64, u64);

fn mirror_id(dir: &Path) -> Option<MirrorId> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir)
        .ok()
        .filter(|m| m.is_dir())
        .map(|m| (m.dev(), m.ino()))
}

/// Reads mirror history under H1-H9. Cheap to build; the first git spawn
/// (only ever for a non-empty id set) is the probe, which checks the
/// mirror is bare and not shallow and learns its hash.
pub struct HistoryWalker {
    git: PathBuf,
    git_dir: PathBuf,
    limits: Limits,
    hook: Option<Arc<dyn SpawnHook>>,
    diag: Option<DiagSink>,
    algo: Mutex<Option<HashAlgo>>,
    /// This walker's number: [`Reachable`] sets are bound to it (L-a).
    id: u64,
    /// [`EVERY_PARENT_LIMIT`]; a test sets a shorter one.
    every_parent_limit: Duration,
}

impl fmt::Debug for HistoryWalker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryWalker")
            .field("git", &self.git)
            .field("git_dir", &self.git_dir)
            .field("limits", &self.limits)
            .field("hook", &self.hook.is_some())
            .field("diag", &self.diag.is_some())
            .finish()
    }
}

impl HistoryWalker {
    /// A walker over the bare mirror `git_dir`. Spawns nothing.
    pub fn new(git_dir: impl Into<PathBuf>, limits: Limits) -> HistoryWalker {
        HistoryWalker {
            git: git_binary(),
            git_dir: git_dir.into(),
            limits,
            hook: None,
            diag: None,
            algo: Mutex::new(None),
            id: NEXT_WALKER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            every_parent_limit: EVERY_PARENT_LIMIT,
        }
    }

    /// Use `git` as the git binary (tests: a fake that hangs or floods, or
    /// a path that does not exist).
    pub fn with_git_binary(mut self, git: impl Into<PathBuf>) -> HistoryWalker {
        self.git = git.into();
        self
    }

    /// This walker with a deadline at most `limit` from now.
    fn within(&self, limit: Duration) -> HistoryWalker {
        let algo = *self.algo.lock().unwrap_or_else(|p| p.into_inner());
        HistoryWalker {
            git: self.git.clone(),
            git_dir: self.git_dir.clone(),
            limits: Limits {
                deadline: self.limits.deadline.min(Instant::now() + limit),
                ..self.limits
            },
            hook: self.hook.clone(),
            diag: self.diag.clone(),
            algo: Mutex::new(algo),
            id: self.id,
            every_parent_limit: self.every_parent_limit,
        }
    }

    /// Install a [`SpawnHook`].
    pub fn with_hook(mut self, hook: Arc<dyn SpawnHook>) -> HistoryWalker {
        self.hook = Some(hook);
        self
    }

    /// Send failing commands' diagnostics (bounded stderr) to `sink`, the
    /// operator log. Without one they are dropped.
    pub fn with_diag(mut self, sink: DiagSink) -> HistoryWalker {
        self.diag = Some(sink);
        self
    }

    /// The limits.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    fn log(&self, msg: impl FnOnce() -> String) {
        if let Some(d) = &self.diag {
            d(&msg());
        }
    }

    /// Spawn one guarded, bounded git command and collect its output.
    fn exec(&self, algo: HashAlgo, args: Vec<OsString>, stdin: Option<Vec<u8>>) -> HResult<Output> {
        check_history_args(&args)?;
        let sub = args[0].to_string_lossy().into_owned();
        if STDIN_WALKERS.contains(&sub.as_str()) && stdin.is_none() {
            return Err(HistoryError::Refused);
        }
        if let Some(s) = &stdin {
            check_stdin(&sub, s)?;
        }
        let Some(mirror) = mirror_id(&self.git_dir) else {
            return Err(HistoryError::Transient);
        };
        let Some(remaining) = self
            .limits
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            return Err(HistoryError::Deadline);
        };
        if let Some(h) = &self.hook {
            h.before_spawn(&args, stdin.as_deref().unwrap_or_default());
        }
        let mut cmd = history_command(&self.git, &self.git_dir, algo);
        cmd.args(&args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.log(|| format!("history: spawn git {sub}: {e}"));
                return Err(HistoryError::Transient);
            }
        };
        if let Err(e) = child::limit_memory(&child, ChildLimits::REQUEST.memory) {
            kill_reap(&mut child);
            self.log(|| format!("history: limit the memory of git {sub}: {e}"));
            return Err(HistoryError::Transient);
        }
        let writer = match (stdin, child.stdin.take()) {
            (Some(data), Some(mut w)) => Some(std::thread::spawn(move || {
                // A write error (the child exited or was killed) is not
                // an answer: the exit status decides.
                let _ = w.write_all(&data);
            })),
            _ => None,
        };
        let (etx, erx) = mpsc::channel();
        if let Some(mut err) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    match err.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let room = STDERR_KEEP - kept.len();
                            kept.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
                let _ = etx.send(kept);
            });
        }
        let (otx, orx) = mpsc::channel();
        let cap = self.limits.max_output_bytes;
        let Some(out) = child.stdout.take() else {
            kill_reap(&mut child);
            return Err(HistoryError::Transient);
        };
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let r = out.take(cap.saturating_add(1)).read_to_end(&mut buf);
            let res = match r {
                Ok(_) if buf.len() as u64 > cap => Err(HistoryError::OutputCap),
                Ok(_) => Ok(buf),
                Err(_) => Err(HistoryError::Transient),
            };
            let _ = otx.send(res);
        });
        let stdout = match orx.recv_timeout(remaining) {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                kill_reap(&mut child);
                self.log(|| format!("history: git {sub}: {e}"));
                return Err(e);
            }
            Err(_) => {
                kill_reap(&mut child);
                self.log(|| format!("history: git {sub}: deadline"));
                return Err(HistoryError::Deadline);
            }
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= self.limits.deadline {
                        kill_reap(&mut child);
                        return Err(HistoryError::Deadline);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => {
                    kill_reap(&mut child);
                    return Err(HistoryError::Transient);
                }
            }
        };
        if let Some(w) = writer {
            let _ = w.join();
        }
        let wait = self
            .limits
            .deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(50));
        let stderr = erx.recv_timeout(wait).unwrap_or_default();
        Ok(Output {
            status,
            stdout,
            stderr,
            mirror,
        })
    }

    /// [`Self::exec`], with a failed git an error whose class comes from
    /// the exit status and the mirror's presence only, never from stderr
    /// (which goes to the operator log, L3): git exiting non-zero while
    /// the same mirror directory (device and inode, taken before the
    /// spawn) is still there is [`HistoryError::Unavailable`] (a missing
    /// object, a broken pack: this mirror cannot serve this history); git
    /// killed by a signal, or the mirror gone or replaced meanwhile, is
    /// [`HistoryError::Transient`]. Only git's own word that it is out of
    /// memory ([`ChildLimits::REQUEST`]) is read from stderr: that is
    /// [`HistoryError::OutputCap`], a budget and not a broken mirror.
    fn run(&self, algo: HashAlgo, args: Vec<OsString>, stdin: Option<Vec<u8>>) -> HResult<Vec<u8>> {
        let sub = args[0].to_string_lossy().into_owned();
        let out = self.exec(algo, args, stdin)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            self.log(|| {
                format!(
                    "history: git {sub} failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                )
            });
            if child::says_out_of_memory(&out.stderr) {
                Err(HistoryError::OutputCap)
            } else if out.status.code().is_some() && mirror_id(&self.git_dir) == Some(out.mirror) {
                Err(HistoryError::Unavailable)
            } else {
                Err(HistoryError::Transient)
            }
        }
    }

    /// The mirror's hash, probing once: bare, not shallow (I-M1), and no
    /// `include` or `includeIf` in its config (L-c). On every
    /// call, a mirror with a non-empty `info/attributes` is
    /// [`HistoryError::Unavailable`] (L2): no `-c` option turns that file
    /// off, and its `-diff` or `diff=<driver>` (with the driver's
    /// `algorithm`) would change line history and blame. A mirror that
    /// vanished is left to the spawn (`Transient`).
    fn probe(&self) -> HResult<HashAlgo> {
        match std::fs::metadata(self.git_dir.join("info").join("attributes")) {
            Ok(m) if m.is_file() && m.len() == 0 => {}
            Ok(_) => return Err(HistoryError::Unavailable),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(HistoryError::Unavailable),
        }
        if let Some(a) = *self.algo.lock().unwrap_or_else(|p| p.into_inner()) {
            return Ok(a);
        }
        // The probe reads no attributes, so the SHA-1 empty tree in
        // `attr.tree` is harmless on a SHA-256 mirror (tested).
        let out = self.run(
            HashAlgo::Sha1,
            args(&[
                "rev-parse",
                "--is-bare-repository",
                "--is-shallow-repository",
                "--show-object-format",
            ]),
            None,
        )?;
        let text = String::from_utf8_lossy(&out);
        let mut lines = text.lines();
        let (Some(bare), Some(shallow), Some(fmt)) = (lines.next(), lines.next(), lines.next())
        else {
            return Err(HistoryError::Unavailable);
        };
        if bare != "true" || shallow != "false" {
            return Err(HistoryError::Unavailable);
        }
        let algo: HashAlgo = fmt.parse().map_err(|_| HistoryError::Unavailable)?;
        // L-c: `includeIf.onbranch:` selects config by the branch `HEAD`
        // names (and `HEAD` may be hidden), so it could set keys the walker
        // does not pin. The stricter reading: any `include.*` or
        // `includeIf.*` key refuses the mirror, since an `include.path` can
        // pull in a file that has one (git lists the keys of included
        // files too). Mirrors are written by the fetcher and have none.
        let keys = self.run(algo, args(CONFIG_PROBE), None)?;
        if mirror_id(&self.git_dir).is_none() {
            // git lists config without complaint when the directory is
            // gone: the listing must come from the mirror itself.
            self.log(|| "history: mirror gone during the config probe".to_owned());
            return Err(HistoryError::Transient);
        }
        if keys.split(|&b| b == 0).any(|k| {
            let k = k.to_ascii_lowercase();
            k.starts_with(b"include.") || k.starts_with(b"includeif.")
        }) {
            return Err(HistoryError::Unavailable);
        }
        *self.algo.lock().unwrap_or_else(|p| p.into_inner()) = Some(algo);
        Ok(algo)
    }

    fn check_ids<'a>(algo: HashAlgo, ids: impl IntoIterator<Item = &'a Oid>) -> HResult<()> {
        if ids.into_iter().all(|i| i.0.len() == algo.hex_len()) {
            Ok(())
        } else {
            Err(HistoryError::Invalid)
        }
    }

    /// Every commit reachable from `tips`, in §3.1's order (committer time
    /// descending, id ascending), merges included. An empty `tips` is an
    /// empty answer and spawns nothing.
    pub fn enumerate(&self, tips: &[Oid]) -> HResult<Enumeration> {
        // The mirror's identity before the walk: a set from a mirror that
        // is later replaced is refused (L-a).
        let mirror = mirror_id(&self.git_dir);
        let done = |keys: Vec<CommitKey>| Enumeration {
            reachable: Reachable {
                ids: keys.iter().map(|k| k.id.clone()).collect(),
                walker: self.id,
                mirror,
            },
            keys,
        };
        if tips.is_empty() {
            return Ok(done(Vec::new()));
        }
        let algo = self.probe()?;
        Self::check_ids(algo, tips)?;
        let out = self.run(
            algo,
            args(&[
                "rev-list",
                "--timestamp",
                "--parents",
                "--stdin",
                "--end-of-options",
            ]),
            Some(ids_stdin(tips)),
        )?;
        let mut keys = Vec::new();
        for line in out.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let mut f = line.split(|&b| b == b' ');
            let time = f
                .next()
                .and_then(|t| std::str::from_utf8(t).ok())
                .and_then(|t| t.parse::<i64>().ok());
            let id = f.next().and_then(Oid::from_bytes);
            let (Some(time), Some(id)) = (time, id) else {
                return Err(HistoryError::Unavailable);
            };
            let parents: Option<Vec<Oid>> = f.map(Oid::from_bytes).collect();
            let Some(parents) = parents else {
                return Err(HistoryError::Unavailable);
            };
            keys.push(CommitKey { time, id, parents });
        }
        sort_history_order(&mut keys);
        Ok(done(keys))
    }

    /// Whether `reachable` may be used for `ids` here (L-a): made by this
    /// walker (else [`HistoryError::Refused`]), every id in it (else
    /// `Refused`), and, when there is anything to read, over the mirror
    /// directory that is still at the path (else
    /// [`HistoryError::Transient`]: the mirror was re-created since).
    fn check_reachable(&self, ids: &[Oid], reachable: &Reachable) -> HResult<()> {
        if reachable.walker != self.id || !ids.iter().all(|i| reachable.contains(i)) {
            return Err(HistoryError::Refused);
        }
        if !ids.is_empty() && mirror_id(&self.git_dir) != reachable.mirror {
            return Err(HistoryError::Transient);
        }
        Ok(())
    }

    /// The changed paths of each of `commits` against its only parent (a
    /// root against the empty tree), from one `diff-tree -r --no-renames
    /// --root --stdin` stream. A merge yields nothing (LD-H3); so does a
    /// commit with no change. With `path`, only changes at that literal
    /// path (or under it, if it names a directory) are listed. An empty
    /// `commits` spawns nothing. Every id must be in `reachable` (the walk
    /// that produced it), else [`HistoryError::Refused`] and nothing runs.
    pub fn changed_paths(
        &self,
        commits: &[Oid],
        reachable: &Reachable,
        path: Option<&[u8]>,
    ) -> HResult<Vec<CommitChanges>> {
        if path.is_some_and(|p| !path_ok(p)) {
            return Err(HistoryError::Invalid);
        }
        self.check_reachable(commits, reachable)?;
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        let algo = self.probe()?;
        Self::check_ids(algo, commits)?;
        let mut a = args(&[
            "diff-tree",
            "-r",
            "--no-renames",
            "--root",
            "-z",
            "--stdin",
            "--end-of-options",
        ]);
        if let Some(p) = path {
            a.push("--".into());
            a.push(OsString::from_vec(p.to_vec()));
        }
        let out = self.run(algo, a, Some(ids_stdin(commits)))?;
        parse_diff_tree(&out).ok_or(HistoryError::Unavailable)
    }

    /// The metadata of each of `ids`, parsed from the raw commit objects
    /// (`cat-file --batch`), in the order given. A commit object reported
    /// missing fails the call with [`HistoryError::Unavailable`] (§2.1
    /// case 4); an object that is not a parseable commit is `None`. Every id
    /// must be in `reachable` (a walk of visible tips), else
    /// [`HistoryError::Refused`] and nothing runs (M1).
    pub fn commits(&self, ids: &[Oid], reachable: &Reachable) -> HResult<Vec<MaybeMeta>> {
        self.check_reachable(ids, reachable)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let algo = self.probe()?;
        self.read_commits(algo, ids)
    }

    /// [`Self::commits`] without the [`Reachable`] check: only for ids the
    /// caller has just proved to be ancestors of its tip
    /// ([`Self::ancestry_ok`]), in blame (L-d). Never public.
    fn read_commits(&self, algo: HashAlgo, ids: &[Oid]) -> HResult<Vec<MaybeMeta>> {
        Self::check_ids(algo, ids)?;
        let out = self.run(algo, args(&["cat-file", "--batch"]), Some(ids_stdin(ids)))?;
        let objs = parse_batch(&out, ids.len()).ok_or(HistoryError::Unavailable)?;
        let mut res = Vec::with_capacity(ids.len());
        for (id, obj) in ids.iter().zip(objs) {
            match obj {
                None => return Err(HistoryError::Unavailable),
                Some((ty, body)) => {
                    let meta = if ty == b"commit" {
                        parse_commit(body)
                    } else {
                        None
                    };
                    res.push((id.clone(), meta));
                }
            }
        }
        Ok(res)
    }

    /// File history (§3.1): the non-merge commits reachable from `tip`
    /// whose diff against their parent (or the empty tree) changes `path`,
    /// in §3.1's order. No history simplification (LD-H5), no rename
    /// following. The answer's [`Reachable`] is the whole walk from `tip`,
    /// so its rows' metadata can be read with [`Self::commits`].
    pub fn file_history(&self, tip: &Oid, path: &[u8]) -> HResult<Enumeration> {
        if !path_ok(path) {
            return Err(HistoryError::Invalid);
        }
        let (keys, reachable) = self.enumerate(std::slice::from_ref(tip))?.into_parts();
        let non_merge: Vec<Oid> = keys
            .iter()
            .filter(|k| !k.is_merge())
            .map(|k| k.id.clone())
            .collect();
        let changed = self.changed_paths(&non_merge, &reachable, Some(path))?;
        let mut dir = path.to_vec();
        dir.push(b'/');
        let hit: std::collections::HashSet<&Oid> = changed
            .iter()
            .filter(|c| {
                c.changes
                    .iter()
                    .any(|e| e.path == path || e.path.starts_with(&dir))
            })
            .map(|c| &c.commit)
            .collect();
        let keys = keys.into_iter().filter(|k| hit.contains(&k.id)).collect();
        Ok(Enumeration { keys, reachable })
    }

    /// The entry at `path` in `commit`'s tree (`ls-tree -l -z`), or `None`.
    /// `commit` must already be known usable.
    pub fn entry_at(&self, commit: &Oid, path: &[u8]) -> HResult<Option<TreeEntry>> {
        if !path_ok(path) {
            return Err(HistoryError::Invalid);
        }
        let algo = self.probe()?;
        Self::check_ids(algo, [commit])?;
        let mut a = args(&["ls-tree", "-l", "-z", "--full-tree", commit.as_str()]);
        a.push("--".into());
        a.push(OsString::from_vec(path.to_vec()));
        let out = self.run(algo, a, None)?;
        let entries = parse_ls_tree(&out).map_err(|_| HistoryError::Unavailable)?;
        Ok(entries.into_iter().find(|e| e.path == path))
    }

    /// The file at `path` in `commit`, its line count and its blob id, or
    /// [`HistoryError::NotFound`] unless it is a regular file or symlink.
    fn file_lines(&self, commit: &Oid, path: &[u8]) -> HResult<usize> {
        let e = self.entry_at(commit, path)?.ok_or(HistoryError::NotFound)?;
        if !matches!(
            e.mode,
            EntryMode::Regular | EntryMode::Executable | EntryMode::Symlink
        ) {
            return Err(HistoryError::NotFound);
        }
        let blob = Oid::parse(&e.oid).map_err(|_| HistoryError::Unavailable)?;
        let algo = self.probe()?;
        let out = self.run(
            algo,
            args(&["cat-file", "--batch"]),
            Some(ids_stdin([&blob])),
        )?;
        let objs = parse_batch(&out, 1).ok_or(HistoryError::Unavailable)?;
        match objs.into_iter().next() {
            Some(Some((ty, body))) if ty == b"blob" => Ok(crate::patch::line_count(body)),
            _ => Err(HistoryError::Unavailable),
        }
    }

    /// Check `start..=end` (1-based) against `n` lines: `None` when the
    /// file is empty, else the range clamped to the file.
    fn clamp(range: Option<(u32, u32)>, n: usize) -> HResult<Option<(u32, u32)>> {
        let n = u32::try_from(n).map_err(|_| HistoryError::OutputCap)?;
        if n == 0 {
            return Ok(None);
        }
        match range {
            None => Ok(Some((1, n))),
            Some((s, e)) if s >= 1 && s <= e && s <= n => Ok(Some((s, e.min(n)))),
            Some(_) => Err(HistoryError::Invalid),
        }
    }

    /// Blame `path` at `tip` (`blame --porcelain`), over `range` (1-based,
    /// inclusive; clamped to the file's end) or the whole file. `tip` must
    /// be a visible tip or usable under p5-server §4.3(b). Under H9: no
    /// mailmap, no ignore-revs file, no `-C`/`-M`/`--contents`; whole-file
    /// renames are followed, as git always does, inside the ancestry.
    pub fn blame(&self, tip: &Oid, path: &[u8], range: Option<(u32, u32)>) -> HResult<Blame> {
        if !path_ok(path) {
            return Err(HistoryError::Invalid);
        }
        let n = self.file_lines(tip, path)?;
        let Some((s, e)) = Self::clamp(range, n)? else {
            return Ok(Blame::default());
        };
        let algo = self.probe()?;
        let mut a = args(&["blame", "--porcelain", "--no-textconv", "-L"]);
        a.push(format!("{s},{e}").into());
        a.push(tip.as_str().into());
        a.push("--".into());
        a.push(OsString::from_vec(path.to_vec()));
        let out = self.run(algo, a, None)?;
        let p = parse_porcelain(&out).ok_or(HistoryError::Unavailable)?;
        // Every id the answer names (each blamed commit and each
        // `previous` parent) must be an ancestor of `tip` (M1, L-d: one
        // bounded check, not a walk of the whole history); then the
        // metadata, in the canonical form, from the commit objects.
        let ids: Vec<Oid> = p.commits.keys().cloned().collect();
        let named = ids.iter().chain(
            p.commits
                .values()
                .filter_map(|(_, prev)| prev.as_ref().map(|(id, _)| id)),
        );
        if !self.ancestry_ok(algo, tip, named)? {
            return Err(HistoryError::Unavailable);
        }
        let metas = self.read_commits(algo, &ids)?;
        let mut commits = BTreeMap::new();
        for ((id, meta), (boundary, previous)) in metas.into_iter().zip(p.commits.into_values()) {
            let m = meta.ok_or(HistoryError::Unavailable)?;
            commits.insert(
                id,
                BlameCommit {
                    summary: m.subject(),
                    message: m.message,
                    author: m.author,
                    committer: m.committer,
                    boundary,
                    previous,
                },
            );
        }
        Ok(Blame {
            lines: p.lines,
            commits,
        })
    }

    /// Line history from `tip`: `log -L<start>,<end>:<path> --no-renames`,
    /// then the commits it skipped at merges ([`Self::line_walk`]):
    /// the commits that changed those lines and, for each, the hunk ranges
    /// before and after. "Changed" is git's own line tracking: plain myers
    /// diffs with no indent heuristic. Blame uses the heuristic, so where
    /// lines repeat the two can name different commits for the same line.
    /// No patch text is kept (N-L2), and renames are not
    /// followed (I-H3), so no range comes from another path. A record
    /// header counts only at a line start and only when the `diff --git`
    /// header follows it (file content is always prefixed, so it cannot
    /// make one); and every row must be in the walk from `tip` (one
    /// `rev-list` first), else the whole answer is
    /// [`HistoryError::Unavailable`] (M1).
    pub fn line_history(
        &self,
        tip: &Oid,
        path: &[u8],
        start: u32,
        end: u32,
    ) -> HResult<Vec<LineHistoryRow>> {
        Ok(self.line_walk(tip, path, start, end, usize::MAX)?.rows)
    }

    /// R123 (audit F2, review M1): may `log -L` from `tip` miss commits
    /// that changed `path`? When it may, [`Self::line_walk`] also walks
    /// every parent. At a merge, `log -L` follows only
    /// one parent whose range is unchanged, and no option makes it walk
    /// the others. Two shapes lose rows:
    /// - commits off `tip`'s first-parent chain changed the file (`side`:
    ///   the `--full-history` count less the `--first-parent` one, a subset
    ///   of it; merges count too, as an evil merge off the chain changes
    ///   lines `log -L` can miss); the walk may skip them;
    /// - a first-parent merge differs from its first parent for the file
    ///   (`--first-parent --merges`): the walk may leave the first-parent
    ///   chain there and skip first-parent commits (a merge that keeps the
    ///   other side's version, or an evil merge that reverts a change).
    ///
    /// [`MergeSides::Unknown`] when the second shape is present: no cheap
    /// count is never low there. Otherwise `side` bounds the missing
    /// commits from above. Every spawn is a `rev-list` with `--count` or
    /// `--max-count=1`, so none can reach the output cap; the deadline
    /// still applies.
    pub fn merge_sides(&self, tip: &Oid, path: &[u8]) -> HResult<MergeSides> {
        if !path_ok(path) {
            return Err(HistoryError::Invalid);
        }
        let algo = self.probe()?;
        Self::check_ids(algo, [tip])?;
        let rev_list = |extra: &[&str]| -> HResult<Vec<u8>> {
            let mut a = args(&["rev-list"]);
            a.extend(args(extra));
            a.extend(args(&["--stdin", "--end-of-options"]));
            a.push("--".into());
            a.push(OsString::from_vec(path.to_vec()));
            self.run(algo, a, Some(ids_stdin([tip])))
        };
        let count = |extra: &[&str]| -> HResult<u64> {
            let out = rev_list(extra)?;
            std::str::from_utf8(&out)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .ok_or(HistoryError::Unavailable)
        };
        let merges = rev_list(&["--first-parent", "--merges", "--max-count=1"])?;
        if merges.iter().any(|b| !b.is_ascii_whitespace()) {
            return Ok(MergeSides::Unknown);
        }
        let all = count(&["--count", "--full-history"])?;
        if all == 0 {
            return Ok(MergeSides::None);
        }
        let first = count(&["--count", "--first-parent"])?;
        Ok(match all.saturating_sub(first) {
            0 => MergeSides::None,
            n => MergeSides::AtMost(n),
        })
    }

    /// Walk the range once and retain its verified origin for paging:
    /// `log -L`'s rows in its order, then, where a merge may have hidden a
    /// change, the rows a walk over every parent adds. Where that walk ran,
    /// every row has its ranges.
    pub fn line_walk(
        &self,
        tip: &Oid,
        path: &[u8],
        start: u32,
        end: u32,
        page_size: usize,
    ) -> HResult<LineWalk> {
        let mirror = mirror_id(&self.git_dir);
        if !path_ok(path) {
            return Err(HistoryError::Invalid);
        }
        let n = self.file_lines(tip, path)?;
        let Some((s, e)) = Self::clamp(Some((start, end)), n)? else {
            return Err(HistoryError::Invalid);
        };
        let algo = self.probe()?;
        let mut l = format!("-L{s},{e}:").into_bytes();
        l.extend_from_slice(path);
        let mut a = vec![OsString::from("log"), OsString::from_vec(l)];
        // The walk behind `log -L` always aligns with plain myers and no
        // indent heuristic, but its patch follows the configuration. The
        // patch must align as the walk does: where lines repeat, a commit
        // the walk lists could otherwise show no hunk in the range.
        a.extend(args(&[
            "--diff-algorithm=myers",
            "--no-indent-heuristic",
            "--no-renames",
            "--no-notes",
            "--no-decorate",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--format=%x00%H",
            "--stdin",
            "--end-of-options",
        ]));
        let out = self.run(algo, a, Some(ids_stdin([tip])))?;
        let mut rows = parse_line_log(&out).ok_or(HistoryError::Unavailable)?;
        if !self.ancestry_ok(algo, tip, rows.iter().map(|r| &r.commit))? {
            return Err(HistoryError::Unavailable);
        }
        // The ancestry proof covers every row. Only this page needs its
        // raw commit objects, which can be much larger than the coordinates.
        let mut page_len = rows.len().min(page_size);
        let ids: Vec<Oid> = rows[..page_len].iter().map(|r| r.commit.clone()).collect();
        if !ids.is_empty() {
            let metas = self.read_commits(algo, &ids)?;
            for (row, (_, meta)) in rows.iter_mut().zip(metas) {
                row.meta = meta;
            }
        }
        // `log -L` follows one parent at a merge unchanged against it. When
        // a merge may have hidden a change, walk every parent, give each row
        // the walk's ranges and add what `log -L` skipped, after its own
        // rows and in the walk's order. This runs after `log -L`'s page is
        // ready: a walk that fails (its time limit, a cap) or disagrees with
        // `log -L` keeps those rows and the shortfall, disclosed, never a
        // silent short answer.
        let mut sides = self.merge_sides(tip, path).ok();
        if matches!(sides, Some(MergeSides::AtMost(_) | MergeSides::Unknown)) {
            let room = page_size.saturating_sub(page_len);
            match self.add_every_parent(algo, tip, path, (s, e), &mut rows, room) {
                Ok(added) => {
                    page_len += added.min(room);
                    sides = Some(MergeSides::None);
                }
                Err(e) => self.log(|| format!("history: line walk over every parent: {e}")),
            }
        }
        Ok(LineWalk {
            rows,
            page_len,
            mirror,
            walker: self.id,
            sides,
        })
    }

    /// Complete `rows`, `log -L`'s answer, from [`Self::every_parent_walk`],
    /// within [`EVERY_PARENT_LIMIT`]. Its rows keep their order and take the
    /// walk's ranges: `log -L` has only those of the sides it followed. The
    /// commits it skipped come after them, each proved an ancestor of `tip`,
    /// the first `room` with their metadata. Returns how many were added.
    /// [`HistoryError::Unavailable`] when `log -L` listed a commit the walk
    /// did not (they disagree, so neither is trusted to be complete) or when
    /// the proof fails. On an error `rows` is as it was.
    fn add_every_parent(
        &self,
        algo: HashAlgo,
        tip: &Oid,
        path: &[u8],
        (s, e): (u32, u32),
        rows: &mut Vec<LineHistoryRow>,
        room: usize,
    ) -> HResult<usize> {
        use std::collections::HashMap;
        let w = self.within(self.every_parent_limit);
        let mut all = w.every_parent_walk(algo, tip, path, s, e)?;
        let at: HashMap<Oid, usize> = all
            .iter()
            .enumerate()
            .map(|(i, r)| (r.commit.clone(), i))
            .collect();
        let Some(found) = rows
            .iter()
            .map(|r| at.get(&r.commit).copied())
            .collect::<Option<Vec<usize>>>()
        else {
            self.log(|| "history: the walk over every parent disagrees with log -L".to_owned());
            return Err(HistoryError::Unavailable);
        };
        drop(at);
        let mut listed = vec![false; all.len()];
        let mut ranges = Vec::with_capacity(found.len());
        for i in found {
            listed[i] = true;
            ranges.push(std::mem::take(&mut all[i].ranges));
        }
        let mut more: Vec<LineHistoryRow> = all
            .into_iter()
            .zip(listed)
            .filter(|(_, listed)| !listed)
            .map(|(r, _)| LineHistoryRow {
                commit: r.commit,
                ranges: r.ranges,
                binary_patch: false,
                meta: None,
            })
            .collect();
        if !w.ancestry_ok(algo, tip, more.iter().map(|r| &r.commit))? {
            return Err(HistoryError::Unavailable);
        }
        let ids: Vec<Oid> = more.iter().take(room).map(|r| r.commit.clone()).collect();
        if !ids.is_empty() {
            let metas = w.read_commits(algo, &ids)?;
            for (row, (_, meta)) in more.iter_mut().zip(metas) {
                row.meta = meta;
            }
        }
        for (row, ranges) in rows.iter_mut().zip(ranges) {
            // A merge or a binary summary has no ranges, and keeps none.
            if !row.ranges.is_empty() {
                row.ranges = ranges;
            }
        }
        let added = more.len();
        rows.extend(more);
        Ok(added)
    }

    /// Line history over every parent ([`lines`]): the file's history graph
    /// from one `rev-list --topo-order --full-history --parents -- <path>`,
    /// and the `-U0` hunks of its edges from `diff-tree --stdin` streams fed
    /// `child parent` pairs, asked only while some range is still live and
    /// kept one stream at a time. Diffs align as `log -L` aligns its own
    /// (myers, no indent heuristic) and are read as text, as `log -L` reads
    /// them; only hunk headers are kept (N-L2). The deadline is checked at
    /// every edge.
    fn every_parent_walk(
        &self,
        algo: HashAlgo,
        tip: &Oid,
        path: &[u8],
        start: u32,
        end: u32,
    ) -> HResult<Vec<lines::WalkRow>> {
        let mut a = args(&[
            "rev-list",
            "--topo-order",
            "--full-history",
            "--parents",
            "--stdin",
            "--end-of-options",
            "--",
        ]);
        a.push(OsString::from_vec(path.to_vec()));
        let out = self.run(algo, a, Some(ids_stdin([tip])))?;
        // The first commit listed stands for the tip. A tip that is not
        // listed did not change the file and is not a merge (merges always
        // are), so its lines are the same at its nearest listed ancestor.
        let g = lines::Graph::parse(&out).ok_or(HistoryError::Unavailable)?;
        drop(out);
        let mut err = HistoryError::Unavailable;
        let mut size = EDGE_CHUNK_FIRST;
        // The edges read last: the first one's index, and their diffs.
        let mut first = 0usize;
        let mut read: Vec<lines::EdgeDiff> = Vec::new();
        let rows = lines::walk(&g, start, end, |i| {
            if Instant::now() >= self.limits.deadline {
                err = HistoryError::Deadline;
                return None;
            }
            if i >= first + read.len() {
                loop {
                    let n = size.min(g.edges() - i);
                    match self.edge_diffs(algo, &g, i..i + n, path) {
                        Ok(d) => {
                            read = d;
                            break;
                        }
                        // Large diffs: fewer at a time.
                        Err(HistoryError::OutputCap) if n > 1 => size = n / 2,
                        Err(e) => {
                            err = e;
                            return None;
                        }
                    }
                }
                first = i;
                size = (size * 2).min(EDGE_CHUNK);
            }
            // Each edge is asked for once.
            let d = read.get_mut(i.checked_sub(first)?)?;
            Some(std::mem::replace(d, lines::EdgeDiff::Unknown))
        });
        rows.ok_or(err)
    }

    /// The diff of `path` across each of `g`'s `edges`, in order: one
    /// `diff-tree --stdin --always` (one header per input line, so the
    /// stream frames by edge), with `-U0` hunks as `log -L` aligns them.
    fn edge_diffs(
        &self,
        algo: HashAlgo,
        g: &lines::Graph,
        edges: std::ops::Range<usize>,
        path: &[u8],
    ) -> HResult<Vec<lines::EdgeDiff>> {
        let mut stdin = Vec::new();
        for i in edges.clone() {
            let (c, p) = g.edge(i);
            stdin.extend_from_slice(c.as_str().as_bytes());
            stdin.push(b' ');
            stdin.extend_from_slice(p.as_str().as_bytes());
            stdin.push(b'\n');
        }
        let mut a = args(&[
            "diff-tree",
            "-p",
            "-U0",
            "--text",
            "--diff-algorithm=myers",
            "--no-indent-heuristic",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--always",
            "--stdin",
            "--end-of-options",
            "--",
        ]);
        a.push(OsString::from_vec(path.to_vec()));
        let out = self.run(algo, a, Some(stdin))?;
        lines::parse_edge_diffs(&out, edges.map(|i| g.edge(i).0), path)
            .ok_or(HistoryError::Unavailable)
    }

    /// Whether every one of `ids` is `tip` or an ancestor of it (L-d): the
    /// check blame and line history run on every id their answer names
    /// (M1), bounded by how deep those ids are, not by the size of the
    /// tip's history. One `cat-file --batch-check` first: every id must
    /// itself be a commit (never peeled, as [`Self::usable`]); then one
    /// `rev-list --max-count=1 --stdin --end-of-options` with the ids as
    /// positives and `^tip`: git prints a commit only if some id is not
    /// reachable from the tip, so an empty answer proves them all. Its walk
    /// stops once everything left is reachable from the tip, so it costs
    /// about the commits between the tip and the oldest id, which blame and
    /// `log -L` have just walked anyway. Skewed dates can only make git
    /// print an id that is in fact reachable (an over-report, so a false
    /// `false`, fail-closed), never hide one that is not. A deadline, as in
    /// [`Self::usable`] (M2), answers `false`, never a leak; so does git
    /// failing while the mirror is there. A vanished mirror is
    /// [`HistoryError::Transient`].
    fn ancestry_ok<'a>(
        &self,
        algo: HashAlgo,
        tip: &Oid,
        ids: impl IntoIterator<Item = &'a Oid>,
    ) -> HResult<bool> {
        let ids: std::collections::BTreeSet<&Oid> = ids.into_iter().filter(|i| *i != tip).collect();
        if ids.is_empty() {
            return Ok(true);
        }
        Self::check_ids(algo, ids.iter().copied().chain([tip]))?;
        let types = match self.run(
            algo,
            args(&["cat-file", "--batch-check"]),
            Some(ids_stdin(ids.iter().copied())),
        ) {
            Ok(o) => o,
            Err(HistoryError::Transient) => return Err(HistoryError::Transient),
            Err(_) => return Ok(false),
        };
        let mut lines = types.split(|&b| b == b'\n');
        for id in &ids {
            let mut f = lines.next().unwrap_or_default().split(|&b| b == b' ');
            if f.next() != Some(id.as_str().as_bytes()) || f.next() != Some(&b"commit"[..]) {
                return Ok(false);
            }
        }
        let mut stdin = ids_stdin(ids.iter().copied());
        stdin.push(b'^');
        stdin.extend_from_slice(tip.as_str().as_bytes());
        stdin.push(b'\n');
        match self.run(
            algo,
            args(&["rev-list", "--max-count=1", "--stdin", "--end-of-options"]),
            Some(stdin),
        ) {
            Ok(out) => Ok(out.is_empty()),
            Err(HistoryError::Transient) => Err(HistoryError::Transient),
            Err(_) => Ok(false),
        }
    }

    /// p5-server §4.3(b) for history: whether `commit` is reachable from
    /// any of `tips`. The object itself must be a commit: it is never
    /// peeled (`merge-base` would peel an annotated tag to its commit, so a
    /// hidden tag object could stand in for a visible commit). One
    /// `cat-file --batch-check` reads the object's type (never its
    /// content, whose size could hit the output cap and so tell an existing
    /// large blob from an absent id); then one `merge-base --is-ancestor`
    /// per tip, every tip asked whatever the earlier answers (H3: the same
    /// spawns whether or not the object exists). A malformed id, a missing
    /// object or one that is not a commit is probed as the empty tree,
    /// which is never an ancestor, and answers `false`; so does git failing
    /// on an id while the mirror exists, and so does a `merge-base` that
    /// passes the deadline (M2). Unusable equals absent. An empty `tips`
    /// answers `false` and spawns nothing.
    pub fn usable(&self, commit: &str, tips: &[Oid]) -> HResult<bool> {
        if tips.is_empty() {
            return Ok(false);
        }
        let algo = self.probe()?;
        Self::check_ids(algo, tips)?;
        let well_formed = Oid::parse(commit)
            .ok()
            .filter(|c| c.0.len() == algo.hex_len());
        // The type check runs for every id, a malformed one included (as
        // the empty tree), so the spawn count is the same for all.
        let checked = well_formed
            .clone()
            .unwrap_or_else(|| Oid(empty_tree(algo).to_owned()));
        let out = self.run(
            algo,
            args(&["cat-file", "--batch-check"]),
            Some(ids_stdin([&checked])),
        )?;
        let line = out.strip_suffix(b"\n").unwrap_or(&out);
        let is_commit = well_formed.is_some() && {
            let mut f = line.split(|&b| b == b' ');
            f.next() == Some(checked.as_str().as_bytes()) && f.next() == Some(&b"commit"[..])
        };
        let candidate = if is_commit {
            checked.as_str().to_owned()
        } else {
            empty_tree(algo).to_owned()
        };
        let mut any = false;
        for tip in tips {
            // A deadline here answers "not reachable from this tip" (M2):
            // the walk from a real hidden commit is slow where the empty
            // tree's is instant, so a distinct error would tell the two
            // apart. Under a deadline a reachable commit can answer
            // `false` too: a false negative, recorded in status/history.md.
            // Every later tip still runs through `exec` (each one fails its
            // own pre-spawn deadline check), so the answer's bytes do not
            // change. But past an ancestry deadline with more than one
            // visible tip, later tips do not spawn, so the spawn count
            // depends on whether the object exists; this is P9's accepted
            // timing signal.
            let out = match self.exec(
                algo,
                args(&["merge-base", "--is-ancestor", &candidate, tip.as_str()]),
                None,
            ) {
                Err(HistoryError::Deadline) => continue,
                r => r?,
            };
            match out.status.code() {
                Some(0) => any |= is_commit,
                Some(1) => {}
                _ => {
                    if !self.git_dir.is_dir() {
                        return Err(HistoryError::Transient);
                    }
                }
            }
        }
        Ok(any)
    }

    /// [`Self::usable`], as a proof: `Some` only when `commit` is a commit
    /// reachable from one of `tips`. Unusable, absent, malformed, a tag,
    /// tree or blob, and a deadline in the ancestry check all answer
    /// `None` with the same spawns (H3); only a vanished mirror
    /// ([`HistoryError::Transient`]), a mirror the probe refuses, or a
    /// deadline before the type check, is an error, and none of them
    /// depends on the id.
    pub fn usable_commit(&self, commit: &str, tips: &[Oid]) -> HResult<Option<Usable>> {
        let mirror = mirror_id(&self.git_dir);
        if !self.usable(commit, tips)? {
            return Ok(None);
        }
        // `usable` answered yes only for a well-formed id of this hash.
        let id = Oid::parse(commit).map_err(|_| HistoryError::Refused)?;
        Ok(Some(Usable {
            id,
            walker: self.id,
            mirror,
        }))
    }

    /// The metadata of a proved commit (`cat-file --batch`, parsed in
    /// Rust, the canonical text form), and its parents as proofs too (an
    /// ancestor of a usable commit is usable). `None` when the object does
    /// not parse as a commit. A proof from another walker is
    /// [`HistoryError::Refused`] before any spawn; one whose mirror has
    /// since been replaced is [`HistoryError::Transient`].
    pub fn commit_meta(&self, c: &Usable) -> HResult<Option<(CommitMeta, Vec<Usable>)>> {
        if c.walker != self.id {
            return Err(HistoryError::Refused);
        }
        if mirror_id(&self.git_dir) != c.mirror {
            return Err(HistoryError::Transient);
        }
        let algo = self.probe()?;
        let mut got = self.read_commits(algo, std::slice::from_ref(&c.id))?;
        let Some((_, meta)) = got.pop() else {
            return Err(HistoryError::Unavailable);
        };
        Ok(meta.map(|m| {
            let parents = m
                .parents
                .iter()
                .map(|p| Usable {
                    id: p.clone(),
                    walker: self.id,
                    mirror: c.mirror,
                })
                .collect();
            (m, parents)
        }))
    }
}

fn args(a: &[&str]) -> Vec<OsString> {
    a.iter().map(OsString::from).collect()
}

fn kill_reap(child: &mut Child) {
    // `Child::kill` sends SIGKILL itself: no `kill` binary is spawned.
    let _ = child.kill();
    let _ = child.wait();
}

/// Parse `diff-tree -r -z --stdin` output: a commit id token, then pairs
/// of `:<modes> <oids> <status>` and path tokens. `None` if malformed.
fn parse_diff_tree(out: &[u8]) -> Option<Vec<CommitChanges>> {
    let mut res: Vec<CommitChanges> = Vec::new();
    let mut toks = out.split(|&b| b == 0);
    while let Some(t) = toks.next() {
        if t.is_empty() {
            continue;
        }
        if t[0] == b':' {
            let meta = std::str::from_utf8(&t[1..]).ok()?;
            let f: Vec<&str> = meta.split(' ').collect();
            if f.len() != 5 || f[4].len() != 1 {
                return None;
            }
            let path = toks.next()?.to_vec();
            res.last_mut()?.changes.push(FileChange {
                old_mode: f[0].to_owned(),
                new_mode: f[1].to_owned(),
                old_oid: f[2].to_owned(),
                new_oid: f[3].to_owned(),
                status: f[4].as_bytes()[0],
                path,
            });
        } else {
            res.push(CommitChanges {
                commit: Oid::from_bytes(t)?,
                changes: Vec::new(),
            });
        }
    }
    Some(res)
}

/// Parse `cat-file --batch` output for `n` requests: `Some((type, body))`
/// per object, `None` per missing one. `None` overall if malformed.
/// One `cat-file --batch` answer: `(type, body)`, or `None` if missing.
type BatchObject<'a> = Option<(&'a [u8], &'a [u8])>;

fn parse_batch(out: &[u8], n: usize) -> Option<Vec<BatchObject<'_>>> {
    let mut res = Vec::with_capacity(n);
    let mut rest = out;
    for _ in 0..n {
        let nl = rest.iter().position(|&b| b == b'\n')?;
        let header = &rest[..nl];
        rest = &rest[nl + 1..];
        if header.ends_with(b" missing") {
            res.push(None);
            continue;
        }
        let mut f = header.split(|&b| b == b' ');
        let (_, ty, size) = (f.next()?, f.next()?, f.next()?);
        let size: usize = std::str::from_utf8(size).ok()?.parse().ok()?;
        if rest.len() < size + 1 || rest[size] != b'\n' {
            return None;
        }
        res.push(Some((ty, &rest[..size])));
        rest = &rest[size + 1..];
    }
    rest.is_empty().then_some(res)
}

/// Parse an identity value: `Name <email> time tz`.
fn parse_ident(v: &[u8], encoding: Option<&[u8]>) -> Option<Ident> {
    let lt = v.iter().position(|&b| b == b'<')?;
    let gt = v.iter().rposition(|&b| b == b'>')?;
    if gt < lt {
        return None;
    }
    let mut name = &v[..lt];
    while let Some((&b' ', head)) = name.split_last() {
        name = head;
    }
    let tail = std::str::from_utf8(&v[gt + 1..]).ok()?.trim();
    let (time, tz) = tail.split_once(' ')?;
    Some(Ident {
        name: decode_text(name, encoding),
        email: decode_text(&v[lt + 1..gt], encoding),
        time: time.parse().ok()?,
        tz: tz.to_owned(),
    })
}

/// Parse a raw commit object. Header continuation lines (`gpgsig`,
/// `mergetag`) start with a space and are skipped with their header.
pub fn parse_commit(body: &[u8]) -> Option<CommitMeta> {
    let (head, message) = match body.windows(2).position(|w| w == b"\n\n") {
        Some(i) => (&body[..i], &body[i + 2..]),
        None => (body.strip_suffix(b"\n").unwrap_or(body), &b""[..]),
    };
    let (mut tree, mut parents, mut author, mut committer, mut encoding) =
        (None, Vec::new(), None, None, None);
    for line in head.split(|&b| b == b'\n') {
        if line.first() == Some(&b' ') {
            continue;
        }
        let (k, v) = match line.iter().position(|&b| b == b' ') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => (line, &b""[..]),
        };
        match k {
            b"tree" if tree.is_none() => tree = Some(Oid::from_bytes(v)?),
            b"parent" => parents.push(Oid::from_bytes(v)?),
            b"author" if author.is_none() => author = Some(v),
            b"committer" if committer.is_none() => committer = Some(v),
            b"encoding" if encoding.is_none() => encoding = Some(v.to_vec()),
            b"tree" | b"author" | b"committer" | b"encoding" => return None,
            _ => {}
        }
    }
    let enc = encoding.as_deref();
    Some(CommitMeta {
        tree: tree?,
        parents,
        author: parse_ident(author?, enc)?,
        committer: parse_ident(committer?, enc)?,
        message: decode_text(message, enc),
        encoding,
    })
}

/// Undo git's C-style path quoting (`"a\tb"`); an unquoted value is
/// returned as is.
pub fn unquote_c(v: &[u8]) -> Option<Vec<u8>> {
    let Some(inner) = v.strip_prefix(b"\"") else {
        return Some(v.to_vec());
    };
    let inner = inner.strip_suffix(b"\"")?;
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        let c = inner[i];
        if c != b'\\' {
            out.push(c);
            i += 1;
            continue;
        }
        let e = *inner.get(i + 1)?;
        let simple = match e {
            b'a' => Some(7),
            b'b' => Some(8),
            b'f' => Some(12),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'v' => Some(11),
            b'\\' => Some(b'\\'),
            b'"' => Some(b'"'),
            _ => None,
        };
        if let Some(s) = simple {
            out.push(s);
            i += 2;
        } else {
            let oct = inner.get(i + 1..i + 4)?;
            if !oct.iter().all(|d| (b'0'..=b'7').contains(d)) {
                return None;
            }
            let v = oct
                .iter()
                .fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0'));
            out.push(u8::try_from(v).ok()?);
            i += 4;
        }
    }
    Some(out)
}

/// Parse `blame --porcelain` output. `None` if malformed.
fn parse_porcelain(out: &[u8]) -> Option<Porcelain> {
    let mut blame = Porcelain::default();
    // A commit's later groups repeat only the header line: their path is
    // the one its previous group named.
    let mut last_path: BTreeMap<Oid, Arc<[u8]>> = BTreeMap::new();
    let mut lines = out.split(|&b| b == b'\n').peekable();
    while let Some(h) = lines.next() {
        if h.is_empty() && lines.peek().is_none() {
            break;
        }
        let hs = std::str::from_utf8(h).ok()?;
        let mut f = hs.split(' ');
        let commit = Oid::parse(f.next()?).ok()?;
        let orig_line: u32 = f.next()?.parse().ok()?;
        let final_line: u32 = f.next()?.parse().ok()?;
        let first = !blame.commits.contains_key(&commit);
        let info = blame.commits.entry(commit.clone()).or_default();
        let mut orig_path = last_path.get(&commit).cloned();
        loop {
            let l = lines.next()?;
            if let Some(text) = l.strip_prefix(b"\t") {
                let orig_path = orig_path?;
                last_path.insert(commit.clone(), orig_path.clone());
                blame.lines.push(BlameLine {
                    commit: commit.clone(),
                    orig_line,
                    final_line,
                    orig_path,
                    text: text.to_vec(),
                });
                break;
            }
            let (k, v) = match l.iter().position(|&b| b == b' ') {
                Some(i) => (&l[..i], &l[i + 1..]),
                None => (l, &b""[..]),
            };
            match k {
                b"filename" => orig_path = Some(unquote_c(v)?.into()),
                _ if !first => {}
                b"boundary" => info.0 = true,
                b"previous" => {
                    let sp = v.iter().position(|&b| b == b' ')?;
                    let id = Oid::from_bytes(&v[..sp])?;
                    info.1 = Some((id, unquote_c(&v[sp + 1..])?));
                }
                _ => {}
            }
        }
    }
    Some(blame)
}

/// Parse `log -L --format=%x00%H` output into commits and hunk ranges.
///
/// The framing is by line, never by NUL alone (M1). A record header is a
/// whole line `<NUL><full hex id>`. It is followed either by an empty line
/// and a line that starts `diff --git ` (a patch with at least one `@@`
/// hunk or a terminal `Binary files … and … differ` summary), or directly
/// by the next header or the end of the output (a merge: git 2.56.1 prints no patch for one,
/// whatever `log.diffMerges` says; it is a row without ranges). Every line
/// of file content in the patch starts with ` `, `+`, `-` or `\`, so a NUL
/// inside content (git treats a file as text when its first 8000 bytes
/// hold none) never starts a line and is never a header. Any other line
/// that starts with a NUL, any other framing, or anything before the
/// first header makes the whole output unparseable.
fn parse_line_log(out: &[u8]) -> Option<Vec<LineHistoryRow>> {
    let mut rows: Vec<LineHistoryRow> = Vec::new();
    // An open text patch needs a hunk before the next record or EOF.
    let mut patched = false;
    let mut lines = out.split(|&b| b == b'\n').peekable();
    while let Some(l) = lines.next() {
        if let Some(id) = l.strip_prefix(b"\0") {
            if patched && rows.last()?.ranges.is_empty() {
                return None;
            }
            let commit = Oid::from_bytes(id)?;
            patched = match lines.peek() {
                None => false,
                Some(n) if n.first() == Some(&0) => false,
                Some([]) => {
                    lines.next();
                    match lines.peek() {
                        None => false,
                        // A merge, from a git that ends its bare header
                        // with a blank line (2.47.1 does, 2.56.1 does
                        // not); the next header is read on its own turn.
                        Some(n) if n.first() == Some(&0) => false,
                        Some(d) => {
                            let patch = d.starts_with(b"diff --git ");
                            let end = d.is_empty();
                            lines.next();
                            if !patch && !(end && lines.peek().is_none()) {
                                return None;
                            }
                            patch
                        }
                    }
                }
                Some(_) => return None,
            };
            rows.push(LineHistoryRow {
                commit,
                ranges: Vec::new(),
                binary_patch: false,
                meta: None,
            });
        } else if let Some(paths) = l.strip_prefix(b"Binary files ") {
            let paths = paths.strip_suffix(b" differ")?;
            let row = rows.last_mut()?;
            if !patched
                || !row.ranges.is_empty()
                || paths.contains(&0)
                || !paths.windows(5).any(|w| w == b" and ")
            {
                return None;
            }
            row.binary_patch = true;
            patched = false;
        } else if let Some(h) = l.strip_prefix(b"@@ -") {
            // A hunk header: its ranges are checked up to the closing
            // ` @@`; what follows is the function-context line, file
            // content, which may hold a NUL or any byte (L-b).
            if !patched {
                return None;
            }
            rows.last_mut()?.ranges.push(parse_hunk_header(h)?);
        } else if (l.contains(&0) && !matches!(l.first(), Some(b' ' | b'+' | b'-' | b'\\')))
            || (rows.is_empty() && !(l.is_empty() && lines.peek().is_none()))
        {
            // A NUL-led line that is not a header, or anything before the
            // first header.
            return None;
        } else if !rows.is_empty() && !patched && !(l.is_empty() && lines.peek().is_none()) {
            // Neither a merge header nor a binary summary has a patch body.
            return None;
        }
    }
    if patched && rows.last()?.ranges.is_empty() {
        return None;
    }
    Some(rows)
}

/// Most edges asked of one `diff-tree --stdin` spawn by the walk over every
/// parent, and how many the first asks for (each spawn doubles it): most
/// ranges die after few edges.
const EDGE_CHUNK: usize = 512;
const EDGE_CHUNK_FIRST: usize = 64;

/// The longest the walk over every parent may run. The request's deadline
/// is up to 100 s (the batch class), and `log -L`'s page is ready before
/// this walk starts: a history made to be slow must not hold that page back
/// for the rest of it.
const EVERY_PARENT_LIMIT: Duration = Duration::from_secs(20);

/// `a[,b] +c[,d] @@...` (after `@@ -`). Only the part before the first
/// ` @@` is read, and it must be ASCII ranges (no NUL); the rest of the
/// line is the function-context text, file content, and is never parsed
/// (L-b: a NUL or a byte that is not UTF-8 there must not fail the
/// answer).
fn parse_hunk_header(h: &[u8]) -> Option<LineRange> {
    let close = h.windows(3).position(|w| w == b" @@")?;
    let s = std::str::from_utf8(&h[..close]).ok()?;
    if s.contains('\0') {
        return None;
    }
    let (old, new) = s.split_once(" +")?;
    let pair = |r: &str| -> Option<(u32, u32)> {
        match r.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (old_start, old_len) = pair(old)?;
    let (new_start, new_len) = pair(new)?;
    Some(LineRange {
        old_start,
        old_len,
        new_start,
        new_len,
    })
}

/// The `OsStr` form of an argument list, for tests and the hook.
pub fn args_to_strings(a: &[OsString]) -> Vec<String> {
    a.iter()
        .map(|s| OsStr::to_string_lossy(s).into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<OsString> {
        args(v)
    }

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn history_args_no_ref_naming_flags() {
        // Every flag and placeholder of H2's list is refused, in each
        // subcommand that could take it.
        for sub in ["rev-list", "log", "diff-tree"] {
            for f in DENIED_FLAGS {
                let v = a(&[sub, f, "--stdin", "--end-of-options"]);
                assert_eq!(
                    check_history_args(&v),
                    Err(HistoryError::Refused),
                    "{sub} {f}"
                );
            }
            for p in [
                "--branches=x",
                "--tags=v*",
                "--remotes=o",
                "--glob=refs/*",
                "--exclude=x",
                "--decorate=full",
                "--decorate-refs=x",
                "--notes=x",
                "-C",
                "-M50",
            ] {
                let v = a(&[sub, p, "--stdin", "--end-of-options"]);
                assert_eq!(
                    check_history_args(&v),
                    Err(HistoryError::Refused),
                    "{sub} {p}"
                );
            }
        }
        for ph in [
            "%d",
            "%D",
            "%G?",
            "%GS",
            "%S",
            "%N",
            "%gd",
            "%(describe)",
            "%(decorate)",
        ] {
            let v = a(&[
                "log",
                &format!("--format=%H{ph}"),
                "--stdin",
                "--end-of-options",
            ]);
            assert_eq!(check_history_args(&v), Err(HistoryError::Refused), "{ph}");
        }
        for named in ["--pretty", "--oneline", "--pretty=fuller"] {
            let v = a(&["log", named, "--stdin", "--end-of-options"]);
            assert_eq!(check_history_args(&v), Err(HistoryError::Refused));
        }
        for sub in [
            "describe",
            "name-rev",
            "notes",
            "for-each-ref",
            "show-ref",
            "symbolic-ref",
            "show",
            "reflog",
            "commit-graph",
            "gc",
        ] {
            assert_eq!(
                check_history_args(&a(&[sub])),
                Err(HistoryError::Refused),
                "{sub}"
            );
        }
        // config is the probe's listing only (L-c).
        assert!(check_history_args(&a(CONFIG_PROBE)).is_ok());
        for bad in [
            &["config", "--list"][..],
            &["config", "--get", "core.bare"],
            &["config", "--list", "--name-only", "-z", "--global"],
            &["config", "core.bare", "false"],
        ] {
            assert!(check_history_args(&a(bad)).is_err(), "{bad:?}");
        }
        // rev-parse is the probe only.
        assert!(check_history_args(&a(&["rev-parse", "--is-shallow-repository"])).is_ok());
        assert!(check_history_args(&a(&["rev-parse", "HEAD"])).is_err());
        assert!(check_history_args(&a(&["rev-parse", "--all"])).is_err());
        // Revision walkers: ids only on stdin, `--end-of-options` last.
        assert!(check_history_args(&a(&["rev-list", "--stdin", "--end-of-options"])).is_ok());
        assert!(check_history_args(&a(&["rev-list", "--stdin"])).is_err());
        assert!(check_history_args(&a(&["rev-list", ID])).is_err());
        assert!(check_history_args(&a(&["rev-list", "--end-of-options", "--stdin"])).is_err());
        assert!(
            check_history_args(&a(&["rev-list", "main", "--stdin", "--end-of-options"])).is_err()
        );
        // Positional ids: full hex only.
        assert!(check_history_args(&a(&["blame", "--porcelain", ID, "--", "f"])).is_ok());
        assert!(check_history_args(&a(&["blame", "--porcelain", "HEAD", "--", "f"])).is_err());
        assert!(check_history_args(&a(&["blame", "--porcelain", "0123abc", "--", "f"])).is_err());
        assert!(
            check_history_args(&a(&["blame", "--porcelain", "-L", "1,x", ID, "--", "f"])).is_err()
        );
        assert!(check_history_args(&a(&["ls-tree", "main", "--", "f"])).is_err());
        assert!(check_history_args(&a(&["merge-base", "--is-ancestor", ID, "main"])).is_err());
        assert!(check_history_args(&a(&["cat-file", "--batch-all-objects"])).is_err());
        assert!(check_history_args(&a(&["cat-file", "--batch-check"])).is_ok());
        assert!(check_history_args(&a(&["cat-file", "--batch", "--batch-check"])).is_err());
        assert!(check_history_args(&a(&["cat-file", "-p", ID])).is_err());
        // `-c` never in the arguments; one path at most.
        assert!(check_history_args(&a(&["log", "-c", "--stdin", "--end-of-options"])).is_err());
        assert!(
            check_history_args(&a(&[
                "diff-tree",
                "--stdin",
                "--end-of-options",
                "--",
                "a",
                "b"
            ]))
            .is_err()
        );
    }

    #[test]
    fn stdin_must_be_bare_ids() {
        assert!(check_stdin("rev-list", format!("{ID}\n").as_bytes()).is_ok());
        // L-d: `^<id>` on rev-list's stdin only, and never alone.
        assert!(check_stdin("rev-list", format!("{ID}\n^{ID}\n").as_bytes()).is_ok());
        assert!(check_stdin("diff-tree", format!("{ID} {ID}\n{ID}\n").as_bytes()).is_ok());
        for (sub, bad) in [
            ("log", format!("{ID}\n^{ID}\n")),
            ("diff-tree", format!("{ID}\n^{ID}\n")),
            ("cat-file", format!("^{ID}\n")),
            ("rev-list", format!("^{ID}\n")),
            ("rev-list", format!("{ID}\n^{}\n", &ID[..12])),
            ("rev-list", format!("{ID}\n^^{ID}\n")),
            ("rev-list", format!("{ID}\n^HEAD\n")),
            ("rev-list", format!("{ID}\n--not\n")),
            // A commit and a parent: diff-tree only, exactly two full ids.
            ("log", format!("{ID} {ID}\n")),
            ("rev-list", format!("{ID} {ID}\n")),
            ("cat-file", format!("{ID} {ID}\n")),
            ("diff-tree", format!("{ID}  {ID}\n")),
            ("diff-tree", format!("{ID} {ID} {ID}\n")),
            ("diff-tree", format!("{ID} {}\n", &ID[..12])),
            ("diff-tree", format!("{ID} --all\n")),
            ("diff-tree", format!("{ID} \n")),
            ("diff-tree", format!(" {ID}\n")),
            ("diff-tree", format!("{ID}\t{ID}\n")),
        ] {
            assert_eq!(
                check_stdin(sub, bad.as_bytes()),
                Err(HistoryError::Refused),
                "{sub} {bad:?}"
            );
        }
        for bad in [
            "".to_owned(),
            "--all\n".to_owned(),
            format!("{ID}\n--all\n"),
            "HEAD\n".to_owned(),
            ID.to_owned(),
            format!("{}\n", ID.to_uppercase()),
        ] {
            assert_eq!(
                check_stdin("rev-list", bad.as_bytes()),
                Err(HistoryError::Refused),
                "{bad:?}"
            );
        }
    }

    /// On a history without merges `log -L` is complete, so the walk over
    /// every parent must list the same commits in the same order with the
    /// same ranges: its rows are read next to `log -L`'s. Lines repeat, so
    /// the alignment matters too. The old side is compared by count only:
    /// git 2.56.1 prints it line by line, so it can leave out part of a
    /// replaced block that it tracks into the parent, or add lines deleted
    /// just outside the range's edge. The walk gives what is tracked.
    #[test]
    fn walk_lists_what_log_l_lists_without_merges() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut rows, mut same) = (0, 0);
        for repo in 0..8 {
            let git_dir = dir.path().join(format!("{repo}.git"));
            let git = |a: &[&str], input: &[u8]| {
                let mut c = git_cmd_at(&git_binary(), &git_dir);
                c.args(a).stdin(Stdio::piped()).stdout(Stdio::piped());
                let mut c = c.spawn().unwrap();
                c.stdin.take().unwrap().write_all(input).unwrap();
                let o = c.wait_with_output().unwrap();
                assert!(o.status.success(), "git {a:?}");
                String::from_utf8(o.stdout).unwrap().trim().to_owned()
            };
            std::fs::create_dir(&git_dir).unwrap();
            git(&["init", "-q", "--bare"], b"");
            const POOL: [&str; 6] = ["", "}", "{", "    return 0;", "a", "b"];
            let path = "my f.c";
            let mut f: Vec<String> = (0..30).map(|i| format!("l{i}")).collect();
            let mut stream = String::new();
            for n in 0..40 {
                for _ in 0..1 + rnd(3) {
                    let i = rnd(f.len());
                    let line = match rnd(3) {
                        0 => format!("t{n}"),
                        _ => POOL[rnd(POOL.len())].to_owned(),
                    };
                    match rnd(4) {
                        0 if f.len() > 12 => drop(f.drain(i..(i + 1 + rnd(3)).min(f.len()))),
                        1 => f.insert(i, line),
                        2 => {
                            let j = (i + 2).min(f.len());
                            let block = f[i..j].to_vec();
                            f.splice(j..j, block);
                        }
                        _ => f[i] = line,
                    }
                }
                let body: String = f.iter().map(|l| format!("{l}\n")).collect();
                stream.push_str(&format!(
                    "commit refs/heads/m\ncommitter A <a@x> {} +0000\ndata 1\nc\n\
                     M 100644 inline \"{path}\"\ndata {}\n{body}\n",
                    1_700_000_000 + n,
                    body.len()
                ));
            }
            git(&["fast-import", "--quiet"], stream.as_bytes());
            let tip = Oid::parse(&git(&["rev-parse", "refs/heads/m"], b"")).unwrap();
            let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(120), 1 << 26));
            for _ in 0..12 {
                let s = 1 + rnd(f.len());
                let e = (s + rnd(12)).min(f.len());
                let (s, e) = (s as u32, e as u32);
                let log = w.line_history(&tip, path.as_bytes(), s, e).unwrap();
                let walk = w
                    .every_parent_walk(HashAlgo::Sha1, &tip, path.as_bytes(), s, e)
                    .unwrap();
                let at = format!("repo {repo}, lines {s}-{e}");
                assert_eq!(walk.len(), log.len(), "{at}");
                for (w, l) in walk.iter().zip(&log) {
                    assert_eq!(w.commit, l.commit, "{at}");
                    assert_eq!(w.ranges.len(), l.ranges.len(), "{at}: {w:?} {l:?}");
                    for (w, l) in w.ranges.iter().zip(&l.ranges) {
                        let new = |r: &LineRange| (r.new_start, r.new_len);
                        assert_eq!(new(w), new(l), "{at}");
                        same += usize::from(w == l);
                        rows += 1;
                    }
                }
            }
        }
        println!("{rows} ranges compared, {same} the same on both sides");
        assert!(rows > 500, "only {rows} ranges compared");
        assert!(same * 10 >= rows * 7, "only {same} of {rows} the same");
    }

    /// The walk over every parent reads the file's name back from the
    /// patch's headers, where git ends a name that has a space with a TAB
    /// and quotes a name that has a TAB, a quote, a backslash or a byte
    /// outside ASCII. A name it misread would look like an unchanged file.
    /// Here a merge reverts `m1`, which only that walk finds.
    #[test]
    fn walk_reads_every_kind_of_path() {
        let dir = tempfile::tempdir().unwrap();
        let paths: [&[u8]; 9] = [
            b"plain",
            b"a space",
            b"a\ttab",
            b"a space\tand tab",
            b"a \"quote\"",
            b"back\\slash",
            "\u{e9}t\u{e9} d".as_bytes(),
            b"not \xff utf-8",
            b"dir b/a space",
        ];
        for (n, path) in paths.iter().enumerate() {
            let git_dir = dir.path().join(format!("{n}.git"));
            std::fs::create_dir(&git_dir).unwrap();
            let git = |a: &[&str], input: &[u8]| {
                let mut c = git_cmd_at(&git_binary(), &git_dir);
                c.args(a).stdin(Stdio::piped()).stdout(Stdio::piped());
                let mut c = c.spawn().unwrap();
                c.stdin.take().unwrap().write_all(input).unwrap();
                let o = c.wait_with_output().unwrap();
                assert!(o.status.success(), "git {a:?}");
                String::from_utf8(o.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "-q", "--bare"], b"");
            // Every byte as an octal escape.
            let name: String = path.iter().map(|b| format!("\\{b:03o}")).collect();
            let commit = |mark: u32, parents: &str, line: &str| {
                format!(
                    "commit refs/heads/m\nmark :{mark}\ncommitter A <a@x> {} +0000\n\
                     data 2\nc{mark}\n{parents}M 100644 inline \"{name}\"\ndata 6\na\n{line}\nc\n\n",
                    1_700_000_000 + mark
                )
            };
            // 1 is the base, 2 a side that leaves the line, 3 (m1) changes
            // it, and 4 merges 2 into 3 with the line as the side has it.
            let stream = commit(1, "", "b")
                + &commit(2, "from :1\n", "b")
                + &commit(3, "from :1\n", "B")
                + &commit(4, "from :3\nmerge :2\n", "b");
            git(&["fast-import", "--quiet"], stream.as_bytes());
            let tip = Oid::parse(&git(&["rev-parse", "refs/heads/m"], b"")).unwrap();
            let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26));
            let walk = w.line_walk(&tip, path, 2, 2, 10).unwrap();
            let got: Vec<String> = walk
                .first_page()
                .iter()
                .map(|r| r.meta.as_ref().unwrap().subject())
                .collect();
            let at = String::from_utf8_lossy(path);
            assert_eq!(got, ["c1", "c3"], "{at}");
            assert_eq!(walk.merge_sides(), Some(MergeSides::None), "{at}");
        }
    }

    /// A bare mirror under `dir` holding `commits`, in order and marked from
    /// 1: each commit's parents (marks) and the bytes of its file `f`.
    /// Subjects are `c<mark>`. Returns the mirror and the commits' ids.
    fn mirror_of(dir: &Path, commits: &[(&[usize], Vec<u8>)]) -> (PathBuf, Vec<Oid>) {
        let git_dir = dir.join("r.git");
        std::fs::create_dir(&git_dir).unwrap();
        let git = |a: &[&str], input: &[u8]| {
            let mut c = git_cmd_at(&git_binary(), &git_dir);
            c.args(a).stdin(Stdio::piped()).stdout(Stdio::piped());
            let mut c = c.spawn().unwrap();
            c.stdin.take().unwrap().write_all(input).unwrap();
            let o = c.wait_with_output().unwrap();
            assert!(o.status.success(), "git {a:?}");
            String::from_utf8(o.stdout).unwrap()
        };
        git(&["init", "-q", "--bare"], b"");
        let mut s: Vec<u8> = Vec::new();
        for (i, (parents, body)) in commits.iter().enumerate() {
            let n = i + 1;
            let subject = format!("c{n}");
            // A branch per commit: one with no parents is a root.
            s.extend_from_slice(
                format!(
                    "commit refs/heads/b{n}\nmark :{n}\ncommitter A <a@x> {} +0000\ndata {}\n{subject}\n",
                    1_700_000_000 + n,
                    subject.len()
                )
                .as_bytes(),
            );
            for (j, p) in parents.iter().enumerate() {
                let word = if j == 0 { "from" } else { "merge" };
                s.extend_from_slice(format!("{word} :{p}\n").as_bytes());
            }
            s.extend_from_slice(format!("M 100644 inline f\ndata {}\n", body.len()).as_bytes());
            s.extend_from_slice(body);
            s.push(b'\n');
        }
        git(&["fast-import", "--quiet"], &s);
        let ids = (1..=commits.len())
            .map(|n| Oid::parse(git(&["rev-parse", &format!("refs/heads/b{n}")], b"").trim()))
            .collect::<Result<_, _>>()
            .unwrap();
        (git_dir, ids)
    }

    fn subjects(w: &LineWalk) -> Vec<String> {
        w.first_page()
            .iter()
            .map(|r| r.meta.as_ref().unwrap().subject())
            .collect()
    }

    /// 1 is the base, 2 a side that leaves line 2, 3 changes it, and 4
    /// merges 2 into 3 with the line as the side has it: `log -L` lists `c1`
    /// alone, the walk over every parent `c3` too. `line` makes the file.
    fn reverting_merge(line: impl Fn(&str) -> Vec<u8>) -> Vec<(&'static [usize], Vec<u8>)> {
        vec![
            (&[], line("b")),
            (&[1], line("b")),
            (&[1], line("B")),
            (&[3, 2], line("b")),
        ]
    }

    /// A git that runs `script` when an argument is `flag`, with `$git` the
    /// real one, and is the real one otherwise.
    fn git_that(dir: &Path, flag: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("git-that");
        let real = git_binary();
        let real = real.display();
        let text = format!(
            "#!/bin/sh\ngit={real}\nfor a in \"$@\"; do if [ \"$a\" = {flag} ]; then\n{script}\n\
             exit; fi; done\nexec \"$git\" \"$@\"\n"
        );
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// Diffs past the output cap are asked for again, fewer at a time; one
    /// that passes it alone fails the walk, and the shortfall stays
    /// disclosed.
    #[test]
    fn walk_splits_large_diffs_and_discloses_one_too_large() {
        struct Diffs(std::sync::atomic::AtomicUsize);
        impl SpawnHook for Diffs {
            fn before_spawn(&self, args: &[OsString], _: &[u8]) {
                if args[0] == "diff-tree" {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        // Every commit rewrites 200 lines of 100 bytes below line 2: an
        // edge's diff is about 40 KB, the file 20 KB.
        let body = |line: &str, n: usize| {
            let mut v = format!("a\n{line}\nc\n");
            for i in 0..200 {
                v.push_str(&format!("{n:050}{i:049}\n"));
            }
            v.into_bytes()
        };
        let parents: Vec<[usize; 1]> = (0..13).map(|i| [i]).collect();
        let mut commits: Vec<(&[usize], Vec<u8>)> = vec![(&[], body("b", 1))];
        for (i, p) in parents.iter().enumerate().skip(1) {
            commits.push((p, body(if i < 6 { "b" } else { "B" }, i + 1)));
        }
        commits.push((&[1], body("b", 14)));
        commits.push((&[13, 14], body("b", 15)));
        let (git_dir, ids) = mirror_of(dir.path(), &commits);
        let run = |cap: u64| {
            let hook = Arc::new(Diffs(Default::default()));
            let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), cap))
                .with_hook(hook.clone());
            let walk = w.line_walk(&ids[14], b"f", 2, 2, 10).unwrap();
            let n = hook.0.load(std::sync::atomic::Ordering::SeqCst);
            (subjects(&walk), walk.merge_sides(), n)
        };
        let full = vec!["c1".to_owned(), "c7".to_owned()];
        assert_eq!(run(1 << 26), (full.clone(), Some(MergeSides::None), 1));
        let (rows, sides, spawns) = run(100_000);
        assert_eq!((rows, sides), (full, Some(MergeSides::None)));
        assert!(spawns > 5, "{spawns} diff-tree spawns");
        let (rows, sides, _) = run(30_000);
        assert_eq!(rows, ["c1"]);
        assert_eq!(sides, Some(MergeSides::Unknown));
    }

    /// Git runs under a memory limit. A diff stream that meets it is asked
    /// for again, fewer edges at a time; one that meets it alone fails the
    /// walk, and the shortfall stays disclosed.
    #[test]
    fn walk_splits_a_stream_that_is_out_of_memory() {
        let dir = tempfile::tempdir().unwrap();
        let file = |l: &str| format!("a\n{l}\nc\n").into_bytes();
        let (git_dir, ids) = mirror_of(dir.path(), &reverting_merge(file));
        let run = |most: usize| {
            let script = format!(
                "in=$(cat)\nif [ $(printf '%s\\n' \"$in\" | wc -l) -gt {most} ]; then\n\
                 echo 'fatal: Out of memory, malloc failed' >&2; exit 128; fi\n\
                 printf '%s\\n' \"$in\" | \"$git\" \"$@\""
            );
            let git = git_that(dir.path(), "--always", &script);
            let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26))
                .with_git_binary(&git);
            let walk = w.line_walk(&ids[3], b"f", 2, 2, 10).unwrap();
            (subjects(&walk), walk.merge_sides())
        };
        let all = vec!["c1".to_owned(), "c3".to_owned()];
        assert_eq!(run(1), (all, Some(MergeSides::None)));
        assert_eq!(run(0), (vec!["c1".to_owned()], Some(MergeSides::Unknown)));
    }

    /// The deadline holds between two edges of one stream, not only at a
    /// spawn: here it passes while the only diff stream is being asked for.
    #[test]
    fn walk_checks_the_deadline_at_every_edge() {
        struct Late(Instant);
        impl SpawnHook for Late {
            fn before_spawn(&self, args: &[OsString], _: &[u8]) {
                if args[0] == "diff-tree" {
                    std::thread::sleep(self.0.saturating_duration_since(Instant::now()));
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let file = |l: &str| format!("a\n{l}\nc\n").into_bytes();
        let (git_dir, ids) = mirror_of(dir.path(), &reverting_merge(file));
        let limits = Limits::new(Duration::from_secs(3), 1 << 26);
        let w = HistoryWalker::new(&git_dir, limits).with_hook(Arc::new(Late(limits.deadline)));
        assert_eq!(
            w.every_parent_walk(HashAlgo::Sha1, &ids[3], b"f", 2, 2),
            Err(HistoryError::Deadline)
        );
    }

    /// A walk that lacks a commit `log -L` lists is not trusted: `log -L`'s
    /// rows stay and the shortfall is disclosed. Here git's graph stops at
    /// the tip.
    #[test]
    fn walk_that_disagrees_with_log_l_is_disclosed() {
        let dir = tempfile::tempdir().unwrap();
        let file = |l: &str| format!("a\n{l}\nc\n").into_bytes();
        let (git_dir, ids) = mirror_of(dir.path(), &reverting_merge(file));
        let git = git_that(dir.path(), "--parents", "cat");
        let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26))
            .with_git_binary(&git);
        // The walk alone answers, wrongly.
        let alone = w
            .every_parent_walk(HashAlgo::Sha1, &ids[3], b"f", 2, 2)
            .unwrap();
        assert_eq!(alone.len(), 1);
        assert_eq!(alone[0].commit, ids[3]);
        let walk = w.line_walk(&ids[3], b"f", 2, 2, 10).unwrap();
        assert_eq!(subjects(&walk), ["c1"]);
        assert_eq!(walk.merge_sides(), Some(MergeSides::Unknown));
    }

    /// A commit that `log -L` lists has the ranges of every side. 2 changed
    /// lines 2 and 5; the side 3 joins lines 2-5, and the merge 5 keeps main
    /// (4). `log -L` follows main alone, so for 2 it gives line 2 only. The
    /// rows keep `log -L`'s order, and the row the walk adds has its ranges.
    #[test]
    fn walk_gives_its_ranges_to_the_rows_of_log_l() {
        let dir = tempfile::tempdir().unwrap();
        let f = |l: &str| l.bytes().flat_map(|b| [b, b'\n']).collect::<Vec<u8>>();
        let commits: [(&[usize], Vec<u8>); 5] = [
            (&[], f("abcdef")),
            (&[1], f("aBcdEf")),
            (&[2], f("aJf")),
            (&[2], f("aJcdEf")),
            (&[4, 3], f("aJcdEf")),
        ];
        let (git_dir, ids) = mirror_of(dir.path(), &commits);
        let got = {
            let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26));
            let walk = w.line_walk(&ids[4], b"f", 2, 2, 10).unwrap();
            assert_eq!(walk.merge_sides(), Some(MergeSides::None));
            let ranges = |r: &LineHistoryRow| -> Vec<_> {
                let of = |r: &LineRange| (r.old_start, r.old_len, r.new_start, r.new_len);
                r.ranges.iter().map(of).collect()
            };
            let rows = walk.first_page().iter().map(ranges);
            subjects(&walk).into_iter().zip(rows).collect::<Vec<_>>()
        };
        let row = |s: &str, r: (u32, u32, u32, u32)| (s.to_owned(), vec![r]);
        assert_eq!(
            got,
            [
                row("c4", (2, 1, 2, 1)),
                row("c2", (2, 4, 2, 4)),
                row("c1", (0, 0, 2, 4)),
                row("c3", (2, 4, 2, 1)),
            ]
        );
    }

    /// Where two sides hold neighbouring lines of one commit, a deletion
    /// between them counts, though no single side has both lines. `log -L`
    /// lists it too: the merge 6 differs from both parents, so git follows
    /// 4 (which has `p`) and 5 (`q`) to 3, which deleted the line between
    /// them, and to 2, which added it.
    #[test]
    fn a_deletion_between_the_lines_of_two_sides_is_listed_as_git_does() {
        let dir = tempfile::tempdir().unwrap();
        let commits: [(&[usize], Vec<u8>); 6] = [
            (&[], b"p\nq\n".to_vec()),
            (&[1], b"p\nd\nq\n".to_vec()),
            (&[2], b"p\nq\n".to_vec()),
            (&[3], b"p\n".to_vec()),
            (&[3], b"q\n".to_vec()),
            (&[4, 5], b"p\nq\n".to_vec()),
        ];
        let (git_dir, ids) = mirror_of(dir.path(), &commits);
        let w = || HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26));
        let walk = w().line_walk(&ids[5], b"f", 1, 2, 10).unwrap();
        assert_eq!(subjects(&walk), ["c6", "c3", "c2", "c1"]);
        assert_eq!(walk.merge_sides(), Some(MergeSides::None));
        // The row shows it: three lines became two.
        let r = walk.first_page()[1].ranges[0];
        assert_eq!((r.old_start, r.old_len), (1, 3));
        assert_eq!((r.new_start, r.new_len), (1, 2));
        // `log -L` alone.
        let git = git_that(dir.path(), "--always", "exit 1");
        let walk = w().with_git_binary(&git);
        let walk = walk.line_walk(&ids[5], b"f", 1, 2, 10).unwrap();
        assert_eq!(subjects(&walk), ["c6", "c3", "c2", "c1"]);
        assert_ne!(walk.merge_sides(), Some(MergeSides::None));
    }

    /// An error after the walk itself has succeeded leaves `log -L`'s rows
    /// as they were, ranges included. The history is that of
    /// `walk_gives_its_ranges_to_the_rows_of_log_l`, so the walk has another
    /// range for `c2`. Here the ancestry proof fails, then the reading of
    /// the added commit.
    #[test]
    fn a_failed_walk_changes_no_row_of_log_l() {
        let dir = tempfile::tempdir().unwrap();
        let f = |l: &str| l.bytes().flat_map(|b| [b, b'\n']).collect::<Vec<u8>>();
        let commits: [(&[usize], Vec<u8>); 5] = [
            (&[], f("abcdef")),
            (&[1], f("aBcdEf")),
            (&[2], f("aJf")),
            (&[2], f("aJcdEf")),
            (&[4, 3], f("aJcdEf")),
        ];
        let (git_dir, ids) = mirror_of(dir.path(), &commits);
        let new = || HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26));
        // `log -L`'s rows: its page when the walk's diffs fail.
        let git = git_that(dir.path(), "--always", "exit 1");
        let w = new().with_git_binary(&git);
        let before = w.line_walk(&ids[4], b"f", 2, 2, 10).unwrap().rows;
        assert_eq!(before.len(), 3);
        let add = |w: &HistoryWalker, rows: &mut Vec<LineHistoryRow>| {
            w.add_every_parent(HashAlgo::Sha1, &ids[4], b"f", (2, 2), rows, 10)
        };
        let mut rows = before.clone();
        assert_eq!(add(&new(), &mut rows), Ok(1));
        assert_ne!(
            rows[..3],
            before[..],
            "no teeth: the walk has the same ranges"
        );
        for flag in ["--batch-check", "--batch"] {
            let git = git_that(dir.path(), flag, "exit 1");
            let mut rows = before.clone();
            assert!(add(&new().with_git_binary(&git), &mut rows).is_err());
            assert_eq!(rows, before, "{flag}");
        }
    }

    /// The walk has a time limit of its own. Past it the answer is
    /// `log -L`'s rows and a disclosed shortfall, long before the request's
    /// deadline. The limit never goes past that deadline.
    #[test]
    fn walk_over_every_parent_has_its_own_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = |l: &str| format!("a\n{l}\nc\n").into_bytes();
        let (git_dir, ids) = mirror_of(dir.path(), &reverting_merge(file));
        let git = git_that(dir.path(), "--always", "exec /bin/sleep 300");
        let limits = Limits::new(Duration::from_secs(120), 1 << 26);
        let mut w = HistoryWalker::new(&git_dir, limits).with_git_binary(&git);
        assert_eq!(w.every_parent_limit, EVERY_PARENT_LIMIT);
        w.every_parent_limit = Duration::from_millis(500);
        let t = Instant::now();
        let walk = w.line_walk(&ids[3], b"f", 2, 2, 10).unwrap();
        assert!(t.elapsed() < Duration::from_secs(60), "{:?}", t.elapsed());
        assert_eq!(subjects(&walk), ["c1"]);
        assert_eq!(walk.merge_sides(), Some(MergeSides::Unknown));
        let left = w.within(Duration::from_secs(3600)).limits.deadline;
        assert_eq!(left, limits.deadline);
        assert!(w.within(Duration::ZERO).limits.deadline <= Instant::now());
    }

    /// Every commit the walk adds is proved an ancestor of the tip, as
    /// `log -L`'s are. Here git's graph names a commit that is not one as a
    /// parent of the base: it is never listed, and the shortfall is
    /// disclosed.
    #[test]
    fn walk_lists_no_commit_outside_the_tip() {
        let dir = tempfile::tempdir().unwrap();
        let file = |l: &str| format!("a\n{l}\nc\n").into_bytes();
        let mut commits = reverting_merge(file);
        commits.push((&[], file("hidden")));
        let (git_dir, ids) = mirror_of(dir.path(), &commits);
        let hidden = ids[4].as_str();
        let git = git_that(
            dir.path(),
            "--parents",
            &format!("\"$git\" \"$@\" | sed '$s/$/ {hidden}/'; echo {hidden}"),
        );
        let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26))
            .with_git_binary(&git);
        let alone = w
            .every_parent_walk(HashAlgo::Sha1, &ids[3], b"f", 2, 2)
            .unwrap();
        assert!(alone.iter().any(|r| r.commit == ids[4]), "no teeth");
        let walk = w.line_walk(&ids[3], b"f", 2, 2, 10).unwrap();
        assert_eq!(subjects(&walk), ["c1"]);
        assert_eq!(walk.merge_sides(), Some(MergeSides::Unknown));
    }

    /// The walk reads a file git calls binary as text, as `log -L`'s own
    /// line tracking does, so its history is complete too. The contents
    /// hold what the stream's framing uses: an id alone on a line, a header
    /// and a hunk.
    #[test]
    fn walk_reads_binary_and_hostile_content() {
        let dir = tempfile::tempdir().unwrap();
        let file = |l: &str| {
            format!("\0\n{l}\n{ID}\ndiff --git a/f b/f\n@@ -1 +1 @@\n--- a/f\n+++ b/g\n{l}")
                .into_bytes()
        };
        let (git_dir, ids) = mirror_of(dir.path(), &reverting_merge(file));
        let w = HistoryWalker::new(&git_dir, Limits::new(Duration::from_secs(60), 1 << 26));
        let walk = w.line_walk(&ids[3], b"f", 2, 7, 10).unwrap();
        assert_eq!(subjects(&walk), ["c1", "c3"]);
        assert_eq!(walk.merge_sides(), Some(MergeSides::None));
    }

    #[test]
    fn oid_is_full_lowercase_hex() {
        assert!(Oid::parse(ID).is_ok());
        assert!(Oid::parse(&"a".repeat(64)).is_ok());
        for bad in [
            "",
            "abc",
            &ID.to_uppercase(),
            &format!("{ID}0"),
            "--all",
            "HEAD",
        ] {
            assert_eq!(Oid::parse(bad), Err(HistoryError::Invalid));
        }
    }

    #[test]
    fn errors_are_fixed_text() {
        for e in [
            HistoryError::Transient,
            HistoryError::Unavailable,
            HistoryError::Deadline,
            HistoryError::OutputCap,
            HistoryError::Invalid,
            HistoryError::NotFound,
            HistoryError::Refused,
        ] {
            assert_eq!(e.to_string(), e.as_str());
        }
    }

    #[test]
    fn parses_commits_with_continuation_headers() {
        let raw = format!(
            "tree {ID}\nparent {ID}\nauthor A B <a@b> 10 +0100\ncommitter C <c@d> 20 -0600\n\
encoding ISO-8859-1\ngpgsig -----BEGIN-----\n line\n -----END-----\n\nsubject\n\nbody\n"
        );
        let m = parse_commit(raw.as_bytes()).unwrap();
        assert_eq!(m.author.name, "A B");
        assert_eq!(m.author.email, "a@b");
        assert_eq!(m.committer.time, 20);
        assert_eq!(m.committer.tz, "-0600");
        assert_eq!(m.parents.len(), 1);
        assert_eq!(m.encoding.as_deref(), Some(&b"ISO-8859-1"[..]));
        assert_eq!(m.message, "subject\n\nbody\n");
        assert_eq!(m.subject(), "subject");
        assert!(parse_commit(b"tree x\n\nmsg").is_none());
        assert!(parse_commit(format!("tree {ID}\n\nmsg").as_bytes()).is_none());
    }

    #[test]
    fn unquotes_c_paths() {
        assert_eq!(unquote_c(b"plain").unwrap(), b"plain");
        assert_eq!(
            unquote_c(b"\"a\\tb\\\"c\\303\\274\"").unwrap(),
            "a\tb\"cü".as_bytes()
        );
        assert!(unquote_c(b"\"bad\\9\"").is_none());
    }

    #[test]
    fn decodes_commit_text_canonically() {
        // UTF-8 by default; invalid bytes one by one as ISO-8859-1.
        assert_eq!(decode_text("caf\u{e9}".as_bytes(), None), "caf\u{e9}");
        assert_eq!(decode_text(b"caf\xe9 \xff", None), "caf\u{e9} \u{ff}");
        assert_eq!(decode_text(b"a\xc3", Some(b"UTF-8")), "a\u{c3}");
        // An ISO-8859-1 header: each byte its own code point, so a UTF-8
        // pair is two characters.
        for e in [&b"ISO-8859-1"[..], b"latin1", b" iso8859-1 ", b"L1"] {
            assert_eq!(decode_text(b"\xc3\xa9", Some(e)), "\u{c3}\u{a9}");
        }
        // Not injective (documented): two byte strings, one text.
        assert_eq!(decode_text(b"\xe9", None), decode_text(b"\xc3\xa9", None));
        // Unknown encodings decode as UTF-8.
        assert_eq!(decode_text(b"\xc3\xa9", Some(b"KOI8-R")), "\u{e9}");
        let mut bytes = format!("tree {ID}\nauthor Ren").into_bytes();
        bytes.extend_from_slice(
            b"\xc3\xa9 <r@x> 1 +0000\ncommitter C <c@d> 2 +0000\nencoding latin1\n\n\nSub\nject  \n\nbody\n",
        );
        let m = parse_commit(&bytes).unwrap();
        assert_eq!(m.author.name, "Ren\u{c3}\u{a9}");
        assert_eq!(m.subject(), "Sub ject");
        // A second encoding header makes the object unparseable.
        let two = format!(
            "tree {ID}\nauthor A <a> 1 +0000\ncommitter C <c> 2 +0000\nencoding a\nencoding b\n\nm\n"
        );
        assert!(parse_commit(two.as_bytes()).is_none());
    }

    #[test]
    fn redacts_identities_and_trailers() {
        // H5's at sign is a defined set, on the canonical text.
        for name in ["a@b", "a\u{ff20}b", "a\u{fe6b}b", "a\u{e0040}b", "x @ y"] {
            assert!(has_at_sign(name), "{name:?}");
            let i = Ident {
                name: name.to_owned(),
                email: "e@x".to_owned(),
                time: 1,
                tz: "+0000".to_owned(),
            };
            let r = redact_ident(&i);
            assert_eq!(r.name, REDACTED);
            assert_eq!(r.email, "");
            assert_eq!((r.time, r.tz.as_str()), (1, "+0000"));
        }
        let plain = Ident {
            name: "D\u{e4}v\u{e9}".to_owned(),
            email: "d@x".to_owned(),
            time: 2,
            tz: "-0100".to_owned(),
        };
        assert_eq!(redact_ident(&plain).name, plain.name);
        assert_eq!(redact_ident(&plain).email, "");
        // Trailers keep their name; a value still holding an at sign goes.
        for (line, want) in [
            ("Signed-off-by: Bob <bob@example.com>", "Signed-off-by: Bob"),
            (
                "Co-authored-by: A <a@x> and B <b@y>",
                "Co-authored-by: A  and B",
            ),
            (
                "Signed-off-by: bob@example.com",
                "Signed-off-by: (redacted)",
            ),
            (
                "Reported-by: B \u{ff1c}b\u{ff20}x\u{ff1e}",
                "Reported-by: (redacted)",
            ),
            ("Acked-by: A <a@x", "Acked-by: A"),
            // Any whitespace, or none, around the token's colon (LOW 1).
            ("Signed-off-by:bob@x.com", "Signed-off-by: (redacted)"),
            ("Signed-off-by:\tA <a@b>", "Signed-off-by: A"),
            ("Signed-off-by : A <a@b>", "Signed-off-by: A"),
            ("  Signed-off-by:A<a@b>", "Signed-off-by: A"),
            ("Signed-off-by:\tbob\u{ff20}x", "Signed-off-by: (redacted)"),
            ("Ref: <no at sign here>", "Ref:"),
            ("fix: the parser", "fix: the parser"),
            ("see <a@b> for more", "see <a@b> for more"),
            ("not a token: <a@b>", "not a token: <a@b>"),
        ] {
            assert_eq!(redact_trailer_line(line), want, "{line:?}");
        }
        assert_eq!(
            redact_message("subject\n\nbody a@b\nSigned-off-by: A <a@b>\n"),
            "subject\n\nbody a@b\nSigned-off-by: A\n"
        );
        // The three spellings, in the trailer block and in the subject
        // (the first paragraph), never keep the address (LOW 1).
        for t in [
            "Signed-off-by:bob@x.com",
            "Signed-off-by:\tB <bob@x.com>",
            "Signed-off-by : B <bob@x.com>",
        ] {
            for msg in [format!("subject\n\n{t}\n"), format!("fix\n{t}\n\nbody\n")] {
                let r = redact_message(&msg);
                assert!(!r.contains("bob@x.com"), "{msg:?} -> {r:?}");
                assert!(!subject_of(&r).contains('@'), "{msg:?}");
            }
        }
    }

    #[test]
    fn line_log_framing_is_by_line() {
        let id = "a".repeat(40);
        let forged = "b".repeat(40);
        let rec = |body: &str| format!("\0{id}\n\ndiff --git a/f b/f\n--- a/f\n+++ b/f\n{body}");
        // A NUL inside a content line is content, whatever follows it.
        let out = rec(&format!(
            "@@ -1,2 +1,2 @@\n x\n+x\0{forged}\n\ndiff --git a/f b/f\n@@ -9,9 +9,9 @@\n"
        ));
        let rows = parse_line_log(out.as_bytes()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].commit.as_str(), id);
        // A header not followed by its blank line and `diff --git` fails.
        let bad = format!("\0{id}\n\n@@ -1 +1 @@\n");
        assert_eq!(parse_line_log(bad.as_bytes()), None);
        // A header alone is a merge: a row without ranges.
        let merge = parse_line_log(format!("\0{id}\n").as_bytes()).unwrap();
        assert!(merge.len() == 1 && merge[0].ranges.is_empty());
        // A line that starts with NUL but is not a header fails; so does
        // anything before the first header.
        let bad = rec(&format!("\0x{forged}\n"));
        assert_eq!(parse_line_log(bad.as_bytes()), None);
        assert_eq!(
            parse_line_log(format!("junk\n{}", rec("")).as_bytes()),
            None
        );
        assert_eq!(parse_line_log(b"").unwrap(), vec![]);
        // A merge (git prints its header alone), between two patched
        // records and last; a merge record with anything after it fails.
        let m = "c".repeat(40);
        let out = format!("\0{m}\n{}\0{m}\n", rec("@@ -1 +1 @@\n-a\n+b\n"));
        let rows = parse_line_log(out.as_bytes()).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].ranges.is_empty() && rows[2].ranges.is_empty());
        assert_eq!(rows[1].ranges.len(), 1);
        assert_eq!(parse_line_log(format!("\0{m}\nstray\n").as_bytes()), None);
        assert_eq!(
            parse_line_log(format!("\0{m}\n@@ -1 +1 @@\n").as_bytes()),
            None
        );
        // An older git (2.47.1, say) ends a merge's bare header
        // with a blank line: in the middle, twice in a row, and last. Only
        // a header or the end may follow it.
        let out = format!(
            "\0{m}\n\n\0{m}\n\n{}\0{m}\n\n",
            rec("@@ -1 +1 @@\n-a\n+b\n")
        );
        let rows = parse_line_log(out.as_bytes()).unwrap();
        let ranges: Vec<usize> = rows.iter().map(|r| r.ranges.len()).collect();
        assert_eq!(ranges, [0, 0, 1, 0]);
        for bad in ["\n", "stray\n", "@@ -1 +1 @@\n", "\0junk\n"] {
            let out = format!("\0{m}\n\n{bad}\0{m}\n");
            assert_eq!(parse_line_log(out.as_bytes()), None, "{bad:?}");
        }
        // A binary summary closes its own record. An incomplete patch
        // still fails, and a binary summary cannot also have line ranges.
        let bin = rec("Binary files a/f and b/f differ\n");
        let rows = parse_line_log(format!("{bin}\0{m}\n{bin}").as_bytes()).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].binary_patch && !rows[1].binary_patch && rows[2].binary_patch);
        assert!(rows.iter().all(|row| row.ranges.is_empty()));
        assert_eq!(parse_line_log(rec("").as_bytes()), None);
        assert_eq!(
            parse_line_log(format!("{bin}@@ -1 +1 @@\n").as_bytes()),
            None
        );
    }

    #[test]
    fn parses_hunk_headers() {
        assert_eq!(
            parse_hunk_header(b"0,0 +1,3 @@").unwrap(),
            LineRange {
                old_start: 0,
                old_len: 0,
                new_start: 1,
                new_len: 3
            }
        );
        assert_eq!(parse_hunk_header(b"4 +4 @@ fn x").unwrap().new_len, 1);
        assert!(parse_hunk_header(b"x +1 @@").is_none());
        // L-b: the function-context text after ` @@` is content: a NUL or
        // a byte that is not UTF-8 there is fine; a NUL in the ranges is
        // not, nor is a header without its closing ` @@`.
        assert_eq!(
            parse_hunk_header(b"4,2 +4,3 @@ fn x\0\xe9 y").unwrap(),
            LineRange {
                old_start: 4,
                old_len: 2,
                new_start: 4,
                new_len: 3
            }
        );
        assert!(parse_hunk_header(b"4\0,2 +4,3 @@ fn").is_none());
        assert!(parse_hunk_header(b"4,2 +4,3\0 @@").is_none());
        assert!(parse_hunk_header(b"4,2 +4,3").is_none());
        let id = "a".repeat(40);
        let out = format!("\0{id}\n\ndiff --git a/f b/f\n@@ -1 +1 @@ ctx\0x\n-a\n+b\n");
        assert_eq!(parse_line_log(out.as_bytes()).unwrap()[0].ranges.len(), 1);
        let out = format!("\0{id}\n\ndiff --git a/f b/f\n@@ -1\0 +1 @@\n");
        assert_eq!(parse_line_log(out.as_bytes()), None);
    }

    #[test]
    fn fixed_config_has_h9() {
        let c = fixed_config(HashAlgo::Sha256);
        for k in [
            "mailmap.blob=",
            "mailmap.file=",
            "log.mailmap=false",
            "log.showSignature=false",
            "diff.renames=false",
            "blame.ignoreRevsFile=",
            "commitGraph.changedPathsVersion=2",
            "core.warnAmbiguousRefs=false",
            "blame.showRoot=false",
            "diff.algorithm=myers",
            "diff.indentHeuristic=true",
            "log.showRoot=true",
            "color.ui=never",
            "i18n.logOutputEncoding=UTF-8",
            "core.attributesFile=/dev/null",
            "core.bigFileThreshold=512m",
        ] {
            assert!(c.iter().any(|x| x == k), "{k}");
        }
        assert!(c.contains(&format!("attr.tree={EMPTY_TREE_SHA256}")));
        assert!(!c.iter().any(|x| x.starts_with("core.commitGraph")));
        let cmd = history_command(Path::new("git"), Path::new("/m.git"), HashAlgo::Sha1);
        let argv = args_to_strings(&cmd.get_args().map(OsString::from).collect::<Vec<_>>());
        assert!(argv.contains(&"--literal-pathspecs".to_owned()));
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "GIT_GRAFT_FILE" && v == Some(OsStr::new(GRAFT_FILE)))
        );
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "GIT_NO_REPLACE_OBJECTS" && v == Some(OsStr::new("1")))
        );
        // L-c: never a lazy fetch from a promisor remote.
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "GIT_NO_LAZY_FETCH" && v == Some(OsStr::new("1")))
        );
    }
}

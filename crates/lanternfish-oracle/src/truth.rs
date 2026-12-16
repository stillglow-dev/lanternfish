//! Compact truth storage (format version 2) and the canonical hit-set digest.
//!
//! Exhaustive truth for common (C3) and literal-free (C7) queries runs to
//! tens of millions of lines per query. One JSON object per hit took a T0
//! run to 90 GB after ~1,350 queries, so truth is now stored as:
//!
//! - **no line text**;
//! - one record per `(repo, ref, path)` group, in canonical order, holding
//!   the group's sorted line numbers as varint deltas, the whole stream
//!   zstd-compressed ([`TruthKind::Lines`]); or, for an *oversized* query
//!   (more hits than the caller's budget), only each group's line count and
//!   group digest ([`TruthKind::GroupDigests`]);
//! - a total hit count, a group count and the canonical BLAKE3 digest of
//!   the sorted hit set, both in the file's end record and in a small JSON
//!   sidecar ([`TruthMeta`]) that can be read without decoding the file.
//!
//! # The canonical digest
//!
//! [`group_digest`] hashes one group: the domain tag `lanternfish-group-v1\0`,
//! then `repo`, `ref_name` and `path` each as a little-endian `u64` byte
//! length followed by the bytes, then the line count and every line number
//! in increasing order, each as a little-endian `u64`.
//!
//! The set digest hashes the domain tag `lanternfish-hitset-v1\0`, the group
//! count as a `u64`, and then every group digest in canonical group order
//! (`(repo, ref_name, path)` by bytes, the order of
//! [`lanternfish_core::GroupKey`]). Groups are non-empty, so the digest is a
//! function of the set of [`lanternfish_core::HitKey`]s alone: the same hits in
//! any order and with any duplicates have the same digest (callers sort and
//! deduplicate before hashing), and moving a `/` from a path into a repo
//! name changes it. [`DigestBuilder`] computes it incrementally and rejects
//! input that is not strictly increasing.
//!
//! Equal digests count as agreement without materializing a diff; only a
//! mismatch needs the lines (or, for oversized truth, the per-group table)
//! to say what differs.
//!
//! # Cache provenance
//!
//! A cached entry is valid only for the exact inputs that produced it:
//! [`cache_key`] hashes the truth format version, the manifest, the query,
//! the tool's prepared arguments, the oracle code version
//! ([`ORACLE_CODE_VERSION`]), a fingerprint of the shared skip rules
//! ([`lanternfish_core::SkipRules::fingerprint`]) and the versions of the rg, grep and git
//! binaries ([`Provenance`]). The sidecar is written last, so an entry
//! without one (a crash mid-write) is recomputed.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;

use anyhow::{Context, bail, ensure};
use lanternfish_core::GroupKey;
/// Re-exported from core, where every index builder can reach it.
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Truth storage format. Version 1 was one JSON hit key per line
/// (`<id>.jsonl` next to `<id>.query.json`); version 2 is this module.
pub const TRUTH_FORMAT_VERSION: u32 = 2;

/// Oracle code version, part of every cache key. Bump it whenever a change
/// to the oracle crate (tool flags, PCRE2 translation, expansion through the
/// reverse index, git grep handling) could change an answer.
pub const ORACLE_CODE_VERSION: &str = "oracle-5";

/// Default `--max-truth-hits`: truth with more hits than this is stored and
/// judged by count and digest only ("oversized").
pub const DEFAULT_MAX_TRUTH_HITS: u64 = 2_000_000;

const MAGIC: &[u8; 7] = b"TGTRUTH";
const TAG_GROUP: u8 = 1;
const TAG_END: u8 = 0;
const ZSTD_LEVEL: i32 = 3;

/// A BLAKE3 digest, shown and serialized as 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest(pub [u8; 32]);

impl Digest {
    /// The digest of the empty hit set.
    pub fn empty_set() -> Digest {
        DigestBuilder::new().finish().digest
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({self})")
    }
}

impl FromStr for Digest {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        ensure!(
            s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()),
            "not a 64-digit hex digest: {s:?}"
        );
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)?;
        }
        Ok(Digest(out))
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

fn lp(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

/// The digest of one group: `lines` must be strictly increasing (checked by
/// [`DigestBuilder`], not here).
pub fn group_digest(repo: &str, ref_name: &str, path: &str, lines: &[u64]) -> Digest {
    let mut h = blake3::Hasher::new();
    h.update(b"lanternfish-group-v1\0");
    lp(&mut h, repo.as_bytes());
    lp(&mut h, ref_name.as_bytes());
    lp(&mut h, path.as_bytes());
    h.update(&(lines.len() as u64).to_le_bytes());
    for l in lines {
        h.update(&l.to_le_bytes());
    }
    Digest(*h.finalize().as_bytes())
}

/// What a finished [`DigestBuilder`] (or truth file) adds up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSummary {
    /// Distinct hits (lines).
    pub hits: u64,
    /// Non-empty `(repo, ref, path)` groups.
    pub groups: u64,
    /// The canonical set digest.
    pub digest: Digest,
}

/// Computes the canonical set digest group by group, checking that groups
/// arrive in strictly increasing canonical order and that each group's lines
/// are strictly increasing and at least 1.
#[derive(Debug, Clone)]
pub struct DigestBuilder {
    groups: Vec<Digest>,
    hits: u64,
    last: Option<(String, String, String)>,
}

impl Default for DigestBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DigestBuilder {
    /// An empty set.
    pub fn new() -> Self {
        DigestBuilder {
            groups: Vec::new(),
            hits: 0,
            last: None,
        }
    }

    fn check_order(&mut self, repo: &str, ref_name: &str, path: &str) -> anyhow::Result<()> {
        if let Some((r, f, p)) = &self.last {
            ensure!(
                (r.as_str(), f.as_str(), p.as_str()) < (repo, ref_name, path),
                "groups out of canonical order: ({r:?}, {f:?}, {p:?}) then \
                 ({repo:?}, {ref_name:?}, {path:?})"
            );
        }
        self.last = Some((repo.to_owned(), ref_name.to_owned(), path.to_owned()));
        Ok(())
    }

    /// Add a group with its lines; returns its group digest. Empty groups
    /// are rejected: they are not part of any hit set.
    pub fn push(
        &mut self,
        repo: &str,
        ref_name: &str,
        path: &str,
        lines: &[u64],
    ) -> anyhow::Result<Digest> {
        ensure!(
            !lines.is_empty(),
            "empty group {repo:?} {ref_name:?} {path:?}"
        );
        ensure!(lines[0] >= 1, "line number 0 in {path:?}");
        ensure!(
            lines.windows(2).all(|w| w[0] < w[1]),
            "lines of {repo:?} {ref_name:?} {path:?} are not strictly increasing"
        );
        self.check_order(repo, ref_name, path)?;
        let d = group_digest(repo, ref_name, path, lines);
        self.groups.push(d);
        self.hits += lines.len() as u64;
        Ok(d)
    }

    /// Add a group known only by its line count and group digest.
    pub fn push_summary(
        &mut self,
        repo: &str,
        ref_name: &str,
        path: &str,
        count: u64,
        digest: Digest,
    ) -> anyhow::Result<()> {
        ensure!(count > 0, "empty group {repo:?} {ref_name:?} {path:?}");
        self.check_order(repo, ref_name, path)?;
        self.groups.push(digest);
        self.hits += count;
        Ok(())
    }

    /// Hits so far.
    pub fn hits(&self) -> u64 {
        self.hits
    }

    /// The set digest.
    pub fn finish(self) -> SetSummary {
        let mut h = blake3::Hasher::new();
        h.update(b"lanternfish-hitset-v1\0");
        h.update(&(self.groups.len() as u64).to_le_bytes());
        for g in &self.groups {
            h.update(&g.0);
        }
        SetSummary {
            hits: self.hits,
            groups: self.groups.len() as u64,
            digest: Digest(*h.finalize().as_bytes()),
        }
    }
}

/// The canonical digest of a set of groups given in any order, with
/// duplicate lines allowed (they are sorted and deduplicated first).
pub fn digest_unsorted<'a>(
    groups: impl IntoIterator<Item = (&'a GroupKey, &'a [u64])>,
) -> anyhow::Result<SetSummary> {
    let mut v: Vec<(&GroupKey, Vec<u64>)> = Vec::new();
    for (g, l) in groups {
        let mut l = l.to_vec();
        l.sort_unstable();
        l.dedup();
        if !l.is_empty() {
            v.push((g, l));
        }
    }
    v.sort_by(|a, b| a.0.cmp(b.0));
    let mut merged: Vec<(&GroupKey, Vec<u64>)> = Vec::with_capacity(v.len());
    for (g, l) in v {
        match merged.last_mut() {
            Some((pg, pl)) if *pg == g => {
                pl.extend(l);
                pl.sort_unstable();
                pl.dedup();
            }
            _ => merged.push((g, l)),
        }
    }
    let mut b = DigestBuilder::new();
    for (g, l) in &merged {
        b.push(&g.repo, &g.ref_name, &g.path, l)?;
    }
    Ok(b.finish())
}

/// What a truth file holds per group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TruthKind {
    /// Every line number.
    Lines,
    /// Only each group's line count and group digest (oversized truth).
    GroupDigests,
}

impl TruthKind {
    fn byte(self) -> u8 {
        match self {
            TruthKind::Lines => 0,
            TruthKind::GroupDigests => 1,
        }
    }

    fn from_byte(b: u8) -> anyhow::Result<Self> {
        Ok(match b {
            0 => TruthKind::Lines,
            1 => TruthKind::GroupDigests,
            _ => bail!("unknown truth kind byte {b}"),
        })
    }
}

/// One group's truth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupLines {
    /// Sorted, distinct line numbers.
    Lines(Vec<u64>),
    /// Line count and group digest only.
    Summary {
        /// Lines in the group.
        count: u64,
        /// [`group_digest`] of the group.
        digest: Digest,
    },
}

impl GroupLines {
    /// Lines in the group.
    pub fn count(&self) -> u64 {
        match self {
            GroupLines::Lines(l) => l.len() as u64,
            GroupLines::Summary { count, .. } => *count,
        }
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// Distinguishes temporary file names written by one process.
static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tmp_path(dest: &Path) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = dest
        .file_name()
        .map_or_else(|| "truth".into(), |s| s.to_string_lossy().into_owned());
    dest.with_file_name(format!(".{name}.tmp.{}.{n}", std::process::id()))
}

/// Writes one truth file. Groups must be pushed in strictly increasing
/// canonical order. The file appears under its final name only on
/// [`TruthWriter::finish`]; dropping an unfinished writer removes the
/// temporary file.
pub struct TruthWriter {
    dest: PathBuf,
    tmp: PathBuf,
    kind: TruthKind,
    enc: Option<zstd::stream::write::Encoder<'static, BufWriter<File>>>,
    digest: DigestBuilder,
    buf: Vec<u8>,
}

impl fmt::Debug for TruthWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TruthWriter")
            .field("dest", &self.dest)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl TruthWriter {
    /// Start writing `dest` (its directory must exist).
    pub fn create(dest: &Path, kind: TruthKind) -> anyhow::Result<Self> {
        let tmp = tmp_path(dest);
        let f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut enc =
            zstd::stream::write::Encoder::new(BufWriter::with_capacity(1 << 20, f), ZSTD_LEVEL)
                .context("starting zstd stream")?;
        let mut header = MAGIC.to_vec();
        header.push(TRUTH_FORMAT_VERSION as u8);
        header.push(kind.byte());
        enc.write_all(&header)?;
        Ok(TruthWriter {
            dest: dest.to_path_buf(),
            tmp,
            kind,
            enc: Some(enc),
            digest: DigestBuilder::new(),
            buf: Vec::new(),
        })
    }

    /// The kind being written.
    pub fn kind(&self) -> TruthKind {
        self.kind
    }

    /// Hits pushed so far.
    pub fn hits(&self) -> u64 {
        self.digest.hits()
    }

    /// Add one group with its strictly increasing line numbers.
    pub fn push(
        &mut self,
        repo: &str,
        ref_name: &str,
        path: &str,
        lines: &[u64],
    ) -> anyhow::Result<()> {
        let gd = self.digest.push(repo, ref_name, path, lines)?;
        let buf = &mut self.buf;
        buf.clear();
        buf.push(TAG_GROUP);
        put_bytes(buf, repo.as_bytes());
        put_bytes(buf, ref_name.as_bytes());
        put_bytes(buf, path.as_bytes());
        put_varint(buf, lines.len() as u64);
        match self.kind {
            TruthKind::Lines => {
                let mut prev = 0;
                for &l in lines {
                    put_varint(buf, l - prev);
                    prev = l;
                }
            }
            TruthKind::GroupDigests => buf.extend_from_slice(&gd.0),
        }
        let enc = self.enc.as_mut().context("truth writer already finished")?;
        enc.write_all(buf)
            .with_context(|| format!("writing {}", self.tmp.display()))
    }

    /// Write the end record, sync and rename into place.
    pub fn finish(mut self) -> anyhow::Result<(SetSummary, u64)> {
        let summary = std::mem::take(&mut self.digest).finish();
        let mut end = vec![TAG_END];
        put_varint(&mut end, summary.groups);
        put_varint(&mut end, summary.hits);
        end.extend_from_slice(&summary.digest.0);
        let mut enc = self.enc.take().context("truth writer already finished")?;
        enc.write_all(&end)?;
        let w = enc.finish().context("finishing zstd stream")?;
        let f = w.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()
            .with_context(|| format!("syncing {}", self.tmp.display()))?;
        drop(f);
        let bytes = fs::metadata(&self.tmp)?.len();
        fs::rename(&self.tmp, &self.dest).with_context(|| {
            format!("renaming {} to {}", self.tmp.display(), self.dest.display())
        })?;
        Ok((summary, bytes))
    }
}

impl Drop for TruthWriter {
    fn drop(&mut self) {
        if self.enc.is_some() {
            self.enc = None;
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

/// Reads a truth file group by group, in canonical order, checking the
/// order, the per-group digests and, at the end, the counts and the set
/// digest against the end record. Any inconsistency is an error: a damaged
/// truth file cannot judge anything.
pub struct TruthReader {
    path: PathBuf,
    dec: zstd::stream::read::Decoder<'static, std::io::BufReader<File>>,
    kind: TruthKind,
    digest: Option<DigestBuilder>,
    done: bool,
}

impl fmt::Debug for TruthReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TruthReader")
            .field("path", &self.path)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

fn read_u8(r: &mut impl Read) -> std::io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_varint(r: &mut impl Read) -> anyhow::Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = read_u8(r)?;
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    bail!("varint too long")
}

fn read_string(r: &mut impl Read) -> anyhow::Result<String> {
    let n = read_varint(r)?;
    ensure!(n <= 1 << 20, "string of {n} bytes");
    let mut b = vec![0u8; n as usize];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8(b)?)
}

impl TruthReader {
    /// Open a truth file.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let f = File::open(path).with_context(|| format!("opening truth {}", path.display()))?;
        let mut dec = zstd::stream::read::Decoder::new(f).context("starting zstd stream")?;
        let mut magic = [0u8; 7];
        dec.read_exact(&mut magic)
            .with_context(|| format!("reading {}", path.display()))?;
        ensure!(&magic == MAGIC, "{} is not a truth file", path.display());
        let version = read_u8(&mut dec)?;
        ensure!(
            u32::from(version) == TRUTH_FORMAT_VERSION,
            "{}: truth format {version}, expected {TRUTH_FORMAT_VERSION}",
            path.display()
        );
        let kind = TruthKind::from_byte(read_u8(&mut dec)?)?;
        Ok(TruthReader {
            path: path.to_path_buf(),
            dec,
            kind,
            digest: Some(DigestBuilder::new()),
            done: false,
        })
    }

    /// What the file holds per group.
    pub fn kind(&self) -> TruthKind {
        self.kind
    }

    fn next_group(&mut self) -> anyhow::Result<Option<(GroupKey, GroupLines)>> {
        let r = &mut self.dec;
        match read_u8(r)? {
            TAG_END => {
                let groups = read_varint(r)?;
                let hits = read_varint(r)?;
                let mut d = [0u8; 32];
                r.read_exact(&mut d)?;
                let mut rest = Vec::new();
                r.read_to_end(&mut rest)?;
                ensure!(rest.is_empty(), "trailing bytes after the end record");
                let got = self.digest.take().context("read past the end")?.finish();
                let want = SetSummary {
                    hits,
                    groups,
                    digest: Digest(d),
                };
                ensure!(
                    got == want,
                    "content does not match its end record: {got:?} vs {want:?}"
                );
                Ok(None)
            }
            TAG_GROUP => {
                let repo = read_string(r)?;
                let ref_name = read_string(r)?;
                let path = read_string(r)?;
                let n = read_varint(r)?;
                let digest = self.digest.as_mut().context("read past the end")?;
                let lines = match self.kind {
                    TruthKind::Lines => {
                        let mut lines = Vec::with_capacity(n.min(1 << 20) as usize);
                        let mut prev = 0u64;
                        for _ in 0..n {
                            prev = prev
                                .checked_add(read_varint(r)?)
                                .context("line number overflow")?;
                            lines.push(prev);
                        }
                        digest.push(&repo, &ref_name, &path, &lines)?;
                        GroupLines::Lines(lines)
                    }
                    TruthKind::GroupDigests => {
                        let mut d = [0u8; 32];
                        r.read_exact(&mut d)?;
                        digest.push_summary(&repo, &ref_name, &path, n, Digest(d))?;
                        GroupLines::Summary {
                            count: n,
                            digest: Digest(d),
                        }
                    }
                };
                Ok(Some((
                    GroupKey {
                        repo,
                        ref_name,
                        path,
                    },
                    lines,
                )))
            }
            t => bail!("unknown record tag {t}"),
        }
    }
}

impl Iterator for TruthReader {
    type Item = anyhow::Result<(GroupKey, GroupLines)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.next_group() {
            Ok(Some(g)) => Some(Ok(g)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(
                    e.context(format!("reading truth {}", self.path.display()))
                ))
            }
        }
    }
}

/// The provenance of an oracle answer: everything outside the manifest and
/// the query that can change it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// [`TRUTH_FORMAT_VERSION`].
    pub truth_format: u32,
    /// The oracle (engine name).
    pub oracle: String,
    /// [`ORACLE_CODE_VERSION`], or the harness's own version for a harness
    /// engine used as truth.
    pub oracle_code: String,
    /// [`lanternfish_core::SkipRules::fingerprint`] of the oracle's rules.
    pub skip_rules: String,
    /// `--version` of every external binary truth depends on, by role
    /// (`rg`, `grep`, `git`), with the resolved path.
    pub tools: BTreeMap<String, String>,
}

impl Provenance {
    /// Provenance for `oracle` at `oracle_code` under `rules`, probing the pinned rg, grep
    /// and git binaries (honouring `$LANTERNFISH_RG`, `$LANTERNFISH_GREP` and
    /// `$LANTERNFISH_GIT`).
    pub fn detect(oracle: &str, oracle_code: &str, rules: &lanternfish_core::SkipRules) -> Self {
        let mut tools = BTreeMap::new();
        for (role, bin) in [
            ("rg", crate::tool::rg_binary()),
            ("grep", crate::tool::grep_binary()),
            ("git", lanternfish_core::git::git_binary()),
        ] {
            tools.insert(role.to_owned(), tool_version(&bin));
        }
        Provenance {
            truth_format: TRUTH_FORMAT_VERSION,
            oracle: oracle.to_owned(),
            oracle_code: oracle_code.to_owned(),
            skip_rules: rules.fingerprint(),
            tools,
        }
    }
}

/// `<path>: <first line of --version>`, or why it could not be run (still a
/// valid key component: a missing tool must not match a present one).
pub fn tool_version(bin: &Path) -> String {
    let out = Command::new(bin)
        .arg("--version")
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let v = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned(),
        Ok(o) => format!("unavailable ({})", o.status),
        Err(e) => format!("unavailable ({e})"),
    };
    format!("{}: {v}", bin.display())
}

/// The cache key of one truth entry: a hex BLAKE3 over every input that can
/// change the answer. `prepared` is the oracle's per-query tool invocation
/// (flags and translated pattern), so a translation change invalidates the
/// entry even if [`ORACLE_CODE_VERSION`] was not bumped.
pub fn cache_key(
    manifest_json: &str,
    query_json: &str,
    prepared: &str,
    provenance: &Provenance,
) -> anyhow::Result<String> {
    let mut h = blake3::Hasher::new();
    h.update(b"lanternfish-truth-key-v2\0");
    for part in [
        manifest_json,
        query_json,
        prepared,
        &serde_json::to_string(provenance)?,
    ] {
        lp(&mut h, part.as_bytes());
    }
    Ok(h.finalize().to_hex().to_string())
}

/// The sidecar of one truth entry, `<id>.meta.json`, written last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruthMeta {
    /// [`TRUTH_FORMAT_VERSION`].
    pub format_version: u32,
    /// Query id.
    pub query_id: String,
    /// [`cache_key`] of the inputs.
    pub cache_key: String,
    /// What the data file holds.
    pub kind: TruthKind,
    /// Distinct hits.
    pub hits: u64,
    /// Groups.
    pub groups: u64,
    /// Canonical set digest.
    pub digest: Digest,
    /// Size of the data file.
    pub bytes: u64,
    /// The inputs, readable.
    pub provenance: Provenance,
}

impl TruthMeta {
    /// The hit-set summary.
    pub fn summary(&self) -> SetSummary {
        SetSummary {
            hits: self.hits,
            groups: self.groups,
            digest: self.digest,
        }
    }
}

/// The two files of one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryPaths {
    /// `<id>.truth.zst`.
    pub data: PathBuf,
    /// `<id>.meta.json`.
    pub meta: PathBuf,
}

/// Reject ids that cannot be file names.
pub fn check_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty() || id.contains(['/', '\\', '\0']) || id.starts_with('.') {
        bail!("query id {id:?} cannot be used as a file name");
    }
    Ok(())
}

/// The files of entry `id` in `dir`.
pub fn entry_paths(dir: &Path, id: &str) -> anyhow::Result<EntryPaths> {
    check_id(id)?;
    Ok(EntryPaths {
        data: dir.join(format!("{id}.truth.zst")),
        meta: dir.join(format!("{id}.meta.json")),
    })
}

/// The cached entry for `id` if it is valid: same format, same cache key,
/// data file present with the recorded size, and holding lines unless the
/// truth is over `max_hits` (an entry stored as group digests under a lower
/// budget is recomputed once the budget covers it).
pub fn load_valid(
    dir: &Path,
    id: &str,
    key: &str,
    max_hits: u64,
) -> anyhow::Result<Option<TruthMeta>> {
    let p = entry_paths(dir, id)?;
    let Ok(text) = fs::read_to_string(&p.meta) else {
        return Ok(None);
    };
    let Ok(meta) = serde_json::from_str::<TruthMeta>(&text) else {
        return Ok(None);
    };
    let size_ok = fs::metadata(&p.data).is_ok_and(|m| m.is_file() && m.len() == meta.bytes);
    let valid = meta.format_version == TRUTH_FORMAT_VERSION
        && meta.query_id == id
        && meta.cache_key == key
        && size_ok
        && (meta.kind == TruthKind::Lines || meta.hits > max_hits);
    Ok(valid.then_some(meta))
}

/// Remove truth files of format version 1 and stale temporary files from
/// `dir`. Returns the bytes freed.
///
/// Only files that are recognisably a format-1 cache are removed, so
/// pointing a cache at some other directory (`lanternfish-oracle run --out`)
/// never deletes unrelated hit files: every `*.jsonl` and `*.query.json`
/// when the harness's `_manifest.json` snapshot is present, otherwise only
/// an `<id>.jsonl` with its `<id>.query.json` next to it.
pub fn remove_legacy(dir: &Path) -> anyhow::Result<u64> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Ok(0);
    };
    let snapshot = dir.join("_manifest.json").is_file();
    // Decide for every file first: deleting a pair's half must not change
    // the verdict on the other half.
    let entries: Vec<fs::DirEntry> = rd.collect::<Result<_, _>>()?;
    let mut doomed = Vec::new();
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let paired = |id: &str| dir.join(format!("{id}.query.json")).is_file();
        let legacy = match () {
            _ if name == "_manifest.json" => true,
            _ if name.starts_with('.') && name.contains(".tmp.") => true,
            _ if name.ends_with(".query.json") => {
                snapshot || dir.join(name.replace(".query.json", ".jsonl")).is_file()
            }
            _ => name
                .strip_suffix(".jsonl")
                .is_some_and(|id| snapshot || paired(id)),
        };
        if legacy && e.file_type()?.is_file() {
            doomed.push(e);
        }
    }
    let mut freed = 0;
    for e in doomed {
        freed += e.metadata().map_or(0, |m| m.len());
        fs::remove_file(e.path())
            .with_context(|| format!("removing legacy truth {}", e.path().display()))?;
    }
    Ok(freed)
}

/// Write entry `id` into `dir`: `write` pushes the groups into a writer of
/// `kind`; then the sidecar is written. Returns the sidecar.
pub fn write_entry(
    dir: &Path,
    id: &str,
    key: &str,
    provenance: &Provenance,
    kind: TruthKind,
    write: impl FnOnce(&mut TruthWriter) -> anyhow::Result<()>,
) -> anyhow::Result<TruthMeta> {
    let p = entry_paths(dir, id)?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // The sidecar marks the entry valid, so it goes first on removal and
    // last on write.
    let _ = fs::remove_file(&p.meta);
    let mut w = TruthWriter::create(&p.data, kind)?;
    write(&mut w)?;
    let (s, bytes) = w.finish()?;
    let meta = TruthMeta {
        format_version: TRUTH_FORMAT_VERSION,
        query_id: id.to_owned(),
        cache_key: key.to_owned(),
        kind,
        hits: s.hits,
        groups: s.groups,
        digest: s.digest,
        bytes,
        provenance: provenance.clone(),
    };
    let tmp = tmp_path(&p.meta);
    fs::write(&tmp, serde_json::to_string_pretty(&meta)? + "\n")
        .with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &p.meta).with_context(|| format!("renaming to {}", p.meta.display()))?;
    Ok(meta)
}

/// Read a sidecar.
pub fn read_meta(path: &Path) -> anyhow::Result<TruthMeta> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// A truth cache directory (`truth/<tier>/<set>/<oracle>/`) for one
/// manifest, one provenance and one hit budget.
#[derive(Debug, Clone)]
pub struct TruthCache {
    dir: PathBuf,
    manifest_json: String,
    provenance: Provenance,
    max_hits: u64,
}

impl TruthCache {
    /// Open (creating) `dir` and remove format-1 leftovers from it. Returns
    /// the cache and the bytes the cleanup freed.
    pub fn open(
        dir: &Path,
        manifest: &lanternfish_core::Manifest,
        provenance: Provenance,
        max_hits: u64,
    ) -> anyhow::Result<(Self, u64)> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let freed = remove_legacy(dir)?;
        Ok((
            TruthCache {
                dir: dir.to_path_buf(),
                manifest_json: manifest.to_json_string()?,
                provenance,
                max_hits,
            },
            freed,
        ))
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The hit budget: truth with more hits is stored as group digests.
    pub fn max_hits(&self) -> u64 {
        self.max_hits
    }

    /// The provenance every entry is keyed on.
    pub fn provenance(&self) -> &Provenance {
        &self.provenance
    }

    /// The cache key of `q`, with `prepared` the oracle's per-query tool
    /// invocation (empty for engines without one).
    pub fn key(&self, q: &lanternfish_core::Query, prepared: &str) -> anyhow::Result<String> {
        cache_key(
            &self.manifest_json,
            &serde_json::to_string(q)?,
            prepared,
            &self.provenance,
        )
    }

    /// The files of entry `id`.
    pub fn paths(&self, id: &str) -> anyhow::Result<EntryPaths> {
        entry_paths(&self.dir, id)
    }

    /// The valid cached entry for `id` under `key`, if any.
    pub fn lookup(&self, id: &str, key: &str) -> anyhow::Result<Option<TruthMeta>> {
        load_valid(&self.dir, id, key, self.max_hits)
    }

    /// Store an answer of `hits` hits given as canonical groups: as lines,
    /// or as group digests when `hits` is over the budget.
    pub fn store<'a>(
        &self,
        id: &str,
        key: &str,
        hits: u64,
        groups: impl IntoIterator<Item = (&'a str, &'a str, &'a str, &'a [u64])>,
    ) -> anyhow::Result<TruthMeta> {
        let kind = if hits > self.max_hits {
            TruthKind::GroupDigests
        } else {
            TruthKind::Lines
        };
        let meta = write_entry(&self.dir, id, key, &self.provenance, kind, |w| {
            for (r, f, p, l) in groups {
                w.push(r, f, p, l)?;
            }
            Ok(())
        })?;
        ensure!(
            meta.hits == hits,
            "truth for {id}: {} hits written, {hits} announced",
            meta.hits
        );
        Ok(meta)
    }

    /// Bytes of entry `id` on disk (data plus sidecar).
    pub fn entry_bytes(&self, id: &str) -> u64 {
        self.paths(id).map_or(0, |p| {
            [p.data, p.meta]
                .iter()
                .map(|f| fs::metadata(f).map_or(0, |m| m.len()))
                .sum()
        })
    }
}

/// The per-query part of an external oracle's cache key: its prepared tool
/// flags and pattern.
pub fn prepared_key(tool: crate::Tool, q: &lanternfish_core::Query) -> anyhow::Result<String> {
    let p = tool.prepare(q)?;
    Ok(serde_json::to_string(&serde_json::json!({
        "tool": tool.name(),
        "flags": p.flags,
        "pattern": p.pattern,
    }))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(repo: &str, path: &str) -> GroupKey {
        GroupKey {
            repo: repo.into(),
            ref_name: "refs/heads/main".into(),
            path: path.into(),
        }
    }

    #[test]
    fn digest_is_canonical() {
        let (a, b, c) = (g("r", "a"), g("r", "b"), g("s", "a"));
        let one =
            digest_unsorted([(&a, &[1u64, 2][..]), (&b, &[5][..]), (&c, &[7, 3][..])]).unwrap();
        // Any order, duplicates, split groups: same digest.
        let two = digest_unsorted([
            (&c, &[3u64, 7, 7][..]),
            (&b, &[5][..]),
            (&a, &[2][..]),
            (&a, &[1, 2][..]),
        ])
        .unwrap();
        assert_eq!(one, two);
        assert_eq!((one.hits, one.groups), (5, 3));
        // One line changed.
        let three =
            digest_unsorted([(&a, &[1u64, 2][..]), (&b, &[6][..]), (&c, &[7, 3][..])]).unwrap();
        assert_ne!(one.digest, three.digest);
        // A `/` moved between fields.
        let x = GroupKey {
            repo: "a/b".into(),
            ref_name: "r".into(),
            path: "c".into(),
        };
        let y = GroupKey {
            repo: "a".into(),
            ref_name: "r".into(),
            path: "b/c".into(),
        };
        assert_ne!(
            digest_unsorted([(&x, &[1u64][..])]).unwrap().digest,
            digest_unsorted([(&y, &[1u64][..])]).unwrap().digest
        );
        assert_eq!(digest_unsorted([]).unwrap().digest, Digest::empty_set());
        assert_ne!(one.digest, Digest::empty_set());
        let hex = one.digest.to_string();
        assert_eq!(hex.parse::<Digest>().unwrap(), one.digest);
        assert_eq!(
            serde_json::to_string(&one.digest).unwrap(),
            format!("\"{hex}\"")
        );
    }

    #[test]
    fn builder_rejects_unsorted_input() {
        let mut b = DigestBuilder::new();
        b.push("r", "f", "b", &[1]).unwrap();
        assert!(b.push("r", "f", "a", &[1]).is_err());
        assert!(b.push("r", "f", "b", &[2]).is_err());
        let mut b = DigestBuilder::new();
        assert!(b.push("r", "f", "a", &[2, 2]).is_err());
        assert!(b.push("r", "f", "a", &[0]).is_err());
        assert!(b.push("r", "f", "a", &[]).is_err());
    }

    fn sample() -> Vec<(GroupKey, Vec<u64>)> {
        vec![
            (g("r", "a"), vec![1, 2, 300, 1 << 40]),
            (g("r", "b"), vec![5]),
            (g("s", "a"), (1..=10_000).collect()),
        ]
    }

    fn write(dir: &Path, kind: TruthKind) -> (PathBuf, SetSummary) {
        let p = dir.join(format!("{kind:?}.truth.zst"));
        let mut w = TruthWriter::create(&p, kind).unwrap();
        for (k, l) in sample() {
            w.push(&k.repo, &k.ref_name, &k.path, &l).unwrap();
        }
        let (s, bytes) = w.finish().unwrap();
        assert_eq!(bytes, fs::metadata(&p).unwrap().len());
        (p, s)
    }

    #[test]
    fn round_trips_both_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let want = digest_unsorted(sample().iter().map(|(k, l)| (k, &l[..]))).unwrap();
        let (p, s) = write(dir.path(), TruthKind::Lines);
        assert_eq!(s, want);
        let got: Vec<_> = TruthReader::open(&p)
            .unwrap()
            .collect::<anyhow::Result<_>>()
            .unwrap();
        let expect: Vec<_> = sample()
            .into_iter()
            .map(|(k, l)| (k, GroupLines::Lines(l)))
            .collect();
        assert_eq!(got, expect);

        let (p, s) = write(dir.path(), TruthKind::GroupDigests);
        assert_eq!(s, want);
        let got: Vec<_> = TruthReader::open(&p)
            .unwrap()
            .collect::<anyhow::Result<_>>()
            .unwrap();
        for ((k, gl), (ek, el)) in got.iter().zip(sample()) {
            assert_eq!(*k, ek);
            assert_eq!(
                *gl,
                GroupLines::Summary {
                    count: el.len() as u64,
                    digest: group_digest(&ek.repo, &ek.ref_name, &ek.path, &el)
                }
            );
        }
        // Compact: 10,004 lines in well under 1 byte per line.
        let (p, _) = write(dir.path(), TruthKind::Lines);
        assert!(fs::metadata(&p).unwrap().len() < 2_000);
        // No temporary files left behind.
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn damaged_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (p, _) = write(dir.path(), TruthKind::Lines);
        let mut raw = zstd::decode_all(File::open(&p).unwrap()).unwrap();
        // Flip a byte of the last delta's group: the end record no longer
        // matches.
        let n = raw.len();
        raw[n - 40] ^= 1;
        let bad = dir.path().join("bad.truth.zst");
        fs::write(&bad, zstd::encode_all(&raw[..], 3).unwrap()).unwrap();
        let r: anyhow::Result<Vec<_>> = TruthReader::open(&bad).unwrap().collect();
        assert!(r.is_err());
        // Truncated.
        let raw = zstd::decode_all(File::open(&p).unwrap()).unwrap();
        fs::write(&bad, zstd::encode_all(&raw[..raw.len() - 10], 3).unwrap()).unwrap();
        let r: anyhow::Result<Vec<_>> = TruthReader::open(&bad).unwrap().collect();
        assert!(r.is_err());
        // Not a truth file.
        fs::write(&bad, b"{\"repo\":\"a\"}\n").unwrap();
        assert!(TruthReader::open(&bad).is_err());
    }

    #[test]
    fn dropped_writer_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.truth.zst");
        {
            let mut w = TruthWriter::create(&p, TruthKind::Lines).unwrap();
            w.push("r", "f", "a", &[1]).unwrap();
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    fn prov() -> Provenance {
        Provenance {
            truth_format: TRUTH_FORMAT_VERSION,
            oracle: "rg".into(),
            oracle_code: ORACLE_CODE_VERSION.into(),
            skip_rules: lanternfish_core::SkipRules::LEGACY_D2.fingerprint(),
            tools: BTreeMap::from([("rg".into(), "/bin/rg: ripgrep 1".into())]),
        }
    }

    #[test]
    fn cache_key_covers_every_input() {
        let base = cache_key("m", "q", "p", &prov()).unwrap();
        assert_eq!(base, cache_key("m", "q", "p", &prov()).unwrap());
        assert_ne!(base, cache_key("m2", "q", "p", &prov()).unwrap());
        assert_ne!(base, cache_key("m", "q2", "p", &prov()).unwrap());
        assert_ne!(base, cache_key("m", "q", "p2", &prov()).unwrap());
        // Field boundaries are length-prefixed.
        assert_ne!(base, cache_key("mq", "", "p", &prov()).unwrap());
        for change in [
            |p: &mut Provenance| p.oracle = "grep".into(),
            |p: &mut Provenance| p.oracle_code = "oracle-0".into(),
            |p: &mut Provenance| p.skip_rules = "other".into(),
            |p: &mut Provenance| {
                p.tools.insert("rg".into(), "/bin/rg: ripgrep 2".into());
            },
            |p: &mut Provenance| {
                p.tools.insert("git".into(), "/bin/git: git 3".into());
            },
        ] {
            let mut p = prov();
            change(&mut p);
            assert_ne!(base, cache_key("m", "q", "p", &p).unwrap());
        }
        let legacy = lanternfish_core::SkipRules::LEGACY_D2.fingerprint();
        assert_eq!(legacy, lanternfish_core::SkipRules::LEGACY_D2.fingerprint());
        assert_eq!(legacy.len(), 64);
    }

    #[test]
    fn entries_validate_key_kind_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // Unrelated hit files (an engine's `--out-dir`) are never removed.
        fs::write(d.join("A.jsonl"), "{}\n").unwrap();
        assert_eq!(remove_legacy(d).unwrap(), 0);
        assert!(d.join("A.jsonl").exists());
        // A format-1 pair is.
        fs::write(d.join("Q.jsonl"), "{}\n").unwrap();
        fs::write(d.join("Q.query.json"), "{}").unwrap();
        assert!(remove_legacy(d).unwrap() > 0);
        assert!(!d.join("Q.jsonl").exists() && !d.join("Q.query.json").exists());
        assert!(d.join("A.jsonl").exists());
        // With the harness's snapshot, every format-1 file goes.
        fs::write(d.join("_manifest.json"), "{}").unwrap();
        assert!(remove_legacy(d).unwrap() > 0);
        assert_eq!(fs::read_dir(d).unwrap().count(), 0);

        let meta = write_entry(d, "Q", "k1", &prov(), TruthKind::Lines, |w| {
            w.push("r", "f", "a", &[1, 2])
        })
        .unwrap();
        assert_eq!((meta.hits, meta.groups), (2, 1));
        assert_eq!(read_meta(&entry_paths(d, "Q").unwrap().meta).unwrap(), meta);
        assert_eq!(load_valid(d, "Q", "k1", 10).unwrap(), Some(meta.clone()));
        assert_eq!(load_valid(d, "Q", "k2", 10).unwrap(), None);
        assert_eq!(load_valid(d, "R", "k1", 10).unwrap(), None);

        // Group digests are valid only while the truth is over the budget.
        write_entry(d, "Q", "k1", &prov(), TruthKind::GroupDigests, |w| {
            w.push("r", "f", "a", &[1, 2])
        })
        .unwrap();
        assert!(load_valid(d, "Q", "k1", 1).unwrap().is_some());
        assert!(load_valid(d, "Q", "k1", 2).unwrap().is_none());

        // A data file of the wrong size invalidates the entry.
        fs::write(entry_paths(d, "Q").unwrap().data, b"x").unwrap();
        assert!(load_valid(d, "Q", "k1", 1).unwrap().is_none());

        for bad in ["", ".x", "a/b", "a\\b"] {
            assert!(entry_paths(d, bad).is_err(), "{bad:?}");
        }
    }
}

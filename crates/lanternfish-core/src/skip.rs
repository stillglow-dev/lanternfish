//! Shared skip rules (strategy P0.2, decisions D2, D16 and D42).
//!
//! **Every oracle and every engine decides what is content-searchable through
//! [`SkipRules::classify`] (or the [`SkipRules::pre_classify`] fast path),
//! with the one rules value it was handed (D42).** Nobody re-implements
//! these checks. Engine and oracle in a comparison get the same value. A file that
//! is not [`Verdict::Index`] contributes no content hits anywhere.
//!
//! Rules, in evaluation order:
//! 1. mode `160000` (gitlink / submodule): [`Verdict::Skip`] — not followed;
//! 2. mode `120000` (symlink): [`Verdict::PathOnly`] — the target is never read;
//! 3. any mode other than `100644`/`100755`: [`Verdict::Skip`];
//! 4. path not valid UTF-8: [`Verdict::Skip`] (quarantined and reported);
//! 5. the path matches a `never_index_content` glob:
//!    [`Verdict::PathOnly`] (`excluded`; never beats always);
//! 6. size over the effective cap: [`Verdict::PathOnly`] (a file of exactly
//!    the cap is indexed; 1 MiB under [`SkipRules::LEGACY_D2`]). The
//!    effective cap is [`SkipRules::max_file_size`], lifted to
//!    [`HARD_MAX_CONTENT_BYTES`] when an `always_index_content` glob matches;
//! 7. a NUL byte in the first 8192 bytes: [`Verdict::PathOnly`] (binary);
//! 8. a Git LFS pointer (size < 1024 and the content starts with
//!    `version https://git-lfs.github.com/spec/v1\n`): [`Verdict::PathOnly`];
//! 9. otherwise [`Verdict::Index`]. Empty files are indexed (and never match).
//!
//! Steps 1 to 6 read the mode, path and size only (the path-dependent
//! part, [`SkipRules::path_cap`]); steps 7 and 8 read the content only
//! ([`SkipRules::content_verdict`]), so a blob's content verdict is the
//! same at every path and may be cached per blob, while the full verdict
//! is per occurrence (`docs/design/content-rules.md` §6.1).

use std::fmt;
use std::sync::Arc;

use regex::RegexSet;
use serde::{Deserialize, Serialize};

/// A git tree-entry mode as printed by `git ls-tree`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryMode {
    /// `100644`
    Regular,
    /// `100755`
    Executable,
    /// `120000`
    Symlink,
    /// `160000` (submodule commit)
    Gitlink,
    /// `040000`; never produced by recursive listings.
    Tree,
    /// Anything else (historic modes such as `100664`), as the octal value.
    Other(u32),
}

impl EntryMode {
    /// Parse the octal mode string from `git ls-tree`.
    pub fn from_octal(s: &str) -> Option<Self> {
        let v = u32::from_str_radix(s, 8).ok()?;
        Some(match v {
            0o100644 => EntryMode::Regular,
            0o100755 => EntryMode::Executable,
            0o120000 => EntryMode::Symlink,
            0o160000 => EntryMode::Gitlink,
            0o040000 => EntryMode::Tree,
            other => EntryMode::Other(other),
        })
    }

    /// The numeric mode.
    pub fn bits(self) -> u32 {
        match self {
            EntryMode::Regular => 0o100644,
            EntryMode::Executable => 0o100755,
            EntryMode::Symlink => 0o120000,
            EntryMode::Gitlink => 0o160000,
            EntryMode::Tree => 0o040000,
            EntryMode::Other(v) => v,
        }
    }
}

impl fmt::Display for EntryMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:06o}", self.bits())
    }
}

/// Why a file is not content-searchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// Gitlink entry (D16: submodules are not followed).
    Submodule,
    /// Symlink (D16: path only).
    Symlink,
    /// Unexpected tree-entry mode.
    UnsupportedMode,
    /// Path bytes are not valid UTF-8.
    NonUtf8Path,
    /// Larger than [`SkipRules::max_file_size`] (D2).
    TooLarge,
    /// NUL byte within the first [`SkipRules::binary_probe_len`] bytes.
    Binary,
    /// Git LFS pointer file (D16).
    LfsPointer,
    /// The path matches a `never_index_content` glob (D42).
    Excluded,
}

impl SkipReason {
    /// Stable snake_case name, as used in stats and reports.
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::Submodule => "submodule",
            SkipReason::Symlink => "symlink",
            SkipReason::UnsupportedMode => "unsupported_mode",
            SkipReason::NonUtf8Path => "non_utf8_path",
            SkipReason::TooLarge => "too_large",
            SkipReason::Binary => "binary",
            SkipReason::LfsPointer => "lfs_pointer",
            SkipReason::Excluded => "excluded",
        }
    }
}

impl SkipReason {
    /// The reason's name on the wire (`skipped[]` entries, listings and
    /// per-ref counts): [`SkipReason::as_str`], except `file_too_large`
    /// and `excluded_by_config`.
    pub fn wire_name(self) -> &'static str {
        match self {
            SkipReason::TooLarge => "file_too_large",
            SkipReason::Excluded => "excluded_by_config",
            other => other.as_str(),
        }
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of the skip rules for one tree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "verdict", content = "reason")]
pub enum Verdict {
    /// Content is searchable.
    Index,
    /// The path exists and is recorded (for path search and reports), but its
    /// content is excluded from content truth.
    PathOnly(SkipReason),
    /// Not recorded at all (beyond skip statistics).
    Skip(SkipReason),
}

impl Verdict {
    /// True only for [`Verdict::Index`].
    pub fn is_indexed(self) -> bool {
        matches!(self, Verdict::Index)
    }

    /// The reason, if not indexed.
    pub fn reason(self) -> Option<SkipReason> {
        match self {
            Verdict::Index => None,
            Verdict::PathOnly(r) | Verdict::Skip(r) => Some(r),
        }
    }
}

/// The skip-rule parameters: a value handed to every engine and oracle
/// (D42; `docs/design/content-rules.md` §3). Two rule values that agree on
/// [`SkipRules::fingerprint`] give the same verdict on every input.
///
/// [`SkipRules::LEGACY_D2`] is D2's 1 MiB rule set, which every frozen
/// evaluation artefact was produced under; its fingerprint is pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipRules {
    /// Files strictly larger than this many bytes are path-only (D2: 1 MiB,
    /// D42: configurable, at most [`HARD_MAX_CONTENT_BYTES`]).
    pub max_file_size: u64,
    /// A NUL within this many leading bytes marks the file binary (8 KiB).
    pub binary_probe_len: usize,
    /// Operator globs (D42.3); `None`: no globs (always `None` when both
    /// lists are empty, so equal rules compare equal).
    globs: Option<Arc<ContentGlobs>>,
}

/// The operator's two glob lists, as written and compiled (one
/// [`RegexSet`] per list: a path costs one set match per list).
#[derive(Clone)]
pub struct ContentGlobs {
    always: Vec<String>,
    never: Vec<String>,
    always_set: RegexSet,
    never_set: RegexSet,
}

impl PartialEq for ContentGlobs {
    fn eq(&self, o: &Self) -> bool {
        self.always == o.always && self.never == o.never
    }
}

impl Eq for ContentGlobs {}

impl fmt::Debug for ContentGlobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContentGlobs")
            .field("always", &self.always)
            .field("never", &self.never)
            .finish()
    }
}

/// At most this many patterns per glob list.
pub const MAX_CONTENT_GLOBS: usize = 256;

/// A glob list entry that does not compile, or a list that is too long.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GlobListError {
    /// Pattern `index` of `list` breaks the canonical glob rule `rule`.
    #[error("{list}[{index}] = {pattern:?}: {rule}")]
    Pattern {
        /// `always_index_content` or `never_index_content`.
        list: &'static str,
        /// Position in the list.
        index: usize,
        /// The pattern as written.
        pattern: String,
        /// The canonical glob rule it broke.
        rule: String,
    },
    /// More than [`MAX_CONTENT_GLOBS`] patterns in `list`.
    #[error("{list}: {count} patterns (at most {MAX_CONTENT_GLOBS})")]
    TooMany {
        /// The list.
        list: &'static str,
        /// How many were given.
        count: usize,
    },
}

fn compile_list(list: &'static str, pats: &[String]) -> Result<RegexSet, GlobListError> {
    if pats.len() > MAX_CONTENT_GLOBS {
        return Err(GlobListError::TooMany {
            list,
            count: pats.len(),
        });
    }
    let mut rx = Vec::with_capacity(pats.len());
    for (index, p) in pats.iter().enumerate() {
        let g = crate::glob::path_glob(p).map_err(|e| GlobListError::Pattern {
            list,
            index,
            pattern: p.clone(),
            rule: e.to_string(),
        })?;
        rx.push(g.regex().to_owned());
    }
    RegexSet::new(&rx).map_err(|e| GlobListError::Pattern {
        list,
        index: 0,
        pattern: String::new(),
        rule: format!("the list does not compile as a set: {e}"),
    })
}

/// First line of a Git LFS pointer file (git-lfs spec v1).
pub const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";
/// LFS pointer files are smaller than this many bytes (git-lfs spec).
pub const LFS_POINTER_MAX_SIZE: u64 = 1024;

/// The product default content cap (D42: 2 MiB).
pub const DEFAULT_MAX_CONTENT_BYTES: u64 = 2 << 20;
/// The content ceiling: no configuration indexes content larger than
/// this. It bounds both `max_content_bytes` and what an
/// `always_index_content` glob lifts a file's size check to (one constant,
/// so the two never disagree), and it is the per-blob bound on memory and
/// verify time against an untrusted repository
/// (`docs/design/content-rules.md` §5).
///
/// 16 MiB (D46). Safe on the regex path because verification is linear
/// with a wall-time budget (`lane/regex-bound`, SF-1). Part of the
/// fingerprint of any rules with globs, so changing it rebuilds exactly
/// those indexes.
pub const HARD_MAX_CONTENT_BYTES: u64 = 16 << 20;

/// The binary probe length every rule set uses (8 KiB).
pub const BINARY_PROBE_LEN: usize = 8192;

/// The serialisable form of a [`SkipRules`], recorded in every index's
/// metadata (docs/design/content-rules.md §4). An index without one was
/// built under [`SkipRules::LEGACY_D2`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesSpec {
    /// [`SkipRules::max_file_size`].
    pub max_content_bytes: u64,
    /// [`SkipRules::binary_probe_len`].
    pub binary_probe_len: usize,
    /// `always_index_content` patterns, as written (omitted when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always_index_content: Vec<String>,
    /// `never_index_content` patterns, as written (omitted when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub never_index_content: Vec<String>,
}

/// A recorded [`RulesSpec`] that no rule set of this build produces.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported content rules {0:?}")]
pub struct BadRulesSpec(pub RulesSpec);

/// A content cap outside `1..=HARD_MAX_CONTENT_BYTES`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("max_content_bytes = {0} is outside 1..={HARD_MAX_CONTENT_BYTES}")]
pub struct CapOutOfRange(pub u64);

impl SkipRules {
    /// D2's rule set: content over 1 MiB is path-only. Every frozen
    /// evaluation artefact (truth caches, the Zoekt baseline, `golden.json`)
    /// was produced under it.
    pub const LEGACY_D2: SkipRules = SkipRules {
        max_file_size: 1 << 20,
        binary_probe_len: BINARY_PROBE_LEN,
        globs: None,
    };

    /// Rules with content cap `max_content_bytes` (validated).
    pub fn with_max_content_bytes(max_content_bytes: u64) -> Result<SkipRules, CapOutOfRange> {
        if max_content_bytes == 0 || max_content_bytes > HARD_MAX_CONTENT_BYTES {
            return Err(CapOutOfRange(max_content_bytes));
        }
        Ok(SkipRules {
            max_file_size: max_content_bytes,
            binary_probe_len: BINARY_PROBE_LEN,
            globs: None,
        })
    }

    /// These rules with the operator's glob lists (each pattern compiled by
    /// the canonical glob code; at most [`MAX_CONTENT_GLOBS`] per list).
    /// Two empty lists give rules equal to `self` without globs.
    pub fn with_globs(
        mut self,
        always: Vec<String>,
        never: Vec<String>,
    ) -> Result<SkipRules, GlobListError> {
        let always_set = compile_list("always_index_content", &always)?;
        let never_set = compile_list("never_index_content", &never)?;
        self.globs = if always.is_empty() && never.is_empty() {
            None
        } else {
            Some(Arc::new(ContentGlobs {
                always,
                never,
                always_set,
                never_set,
            }))
        };
        Ok(self)
    }

    /// True when any glob is configured.
    pub fn has_globs(&self) -> bool {
        self.globs.is_some()
    }

    /// The largest blob any path can have content-indexed under these
    /// rules: the bound on what one blob may cost to read and index.
    pub fn max_effective_cap(&self) -> u64 {
        match &self.globs {
            Some(g) if !g.always.is_empty() => self.max_file_size.max(HARD_MAX_CONTENT_BYTES),
            _ => self.max_file_size,
        }
    }

    /// The serialisable form of these rules.
    pub fn spec(&self) -> RulesSpec {
        let (always, never) = match &self.globs {
            Some(g) => (g.always.clone(), g.never.clone()),
            None => (Vec::new(), Vec::new()),
        };
        RulesSpec {
            max_content_bytes: self.max_file_size,
            binary_probe_len: self.binary_probe_len,
            always_index_content: always,
            never_index_content: never,
        }
    }

    /// The rules a [`RulesSpec`] names. Only specs this build can produce
    /// are accepted (a validated cap, the standard probe), so a corrupt or
    /// foreign spec fails closed.
    pub fn from_spec(spec: &RulesSpec) -> Result<SkipRules, BadRulesSpec> {
        if spec.binary_probe_len != BINARY_PROBE_LEN {
            return Err(BadRulesSpec(spec.clone()));
        }
        let bad = || BadRulesSpec(spec.clone());
        SkipRules::with_max_content_bytes(spec.max_content_bytes)
            .map_err(|_| bad())?
            .with_globs(
                spec.always_index_content.clone(),
                spec.never_index_content.clone(),
            )
            .map_err(|_| bad())
    }

    /// How many leading content bytes [`SkipRules::classify`] needs to decide.
    pub fn content_probe_len(&self) -> usize {
        self.binary_probe_len.max(LFS_POINTER_MAX_SIZE as usize)
    }

    /// Decide from metadata alone. Returns `Some(verdict)` when mode, path or
    /// size settle it, or `None` when the content must be inspected (then call
    /// [`SkipRules::classify`]). Lets lanes avoid reading skipped blobs.
    pub fn pre_classify(&self, mode: EntryMode, size: u64, path: &[u8]) -> Option<Verdict> {
        match self.path_cap(mode, path) {
            Err(v) => Some(v),
            Ok(cap) if size > cap => Some(Verdict::PathOnly(SkipReason::TooLarge)),
            Ok(_) => None,
        }
    }

    /// The path-dependent part of the verdict (steps 1 to 5): `Err` with
    /// the verdict when mode or path settle it, else `Ok` with the
    /// effective size cap for this path (step 6 compares against it).
    pub fn path_cap(&self, mode: EntryMode, path: &[u8]) -> Result<u64, Verdict> {
        match mode {
            EntryMode::Gitlink => return Err(Verdict::Skip(SkipReason::Submodule)),
            EntryMode::Symlink => return Err(Verdict::PathOnly(SkipReason::Symlink)),
            EntryMode::Regular | EntryMode::Executable => {}
            EntryMode::Tree | EntryMode::Other(_) => {
                return Err(Verdict::Skip(SkipReason::UnsupportedMode));
            }
        }
        let Ok(path) = std::str::from_utf8(path) else {
            return Err(Verdict::Skip(SkipReason::NonUtf8Path));
        };
        let Some(g) = &self.globs else {
            return Ok(self.max_file_size);
        };
        if g.never_set.is_match(path) {
            return Err(Verdict::PathOnly(SkipReason::Excluded));
        }
        if g.always_set.is_match(path) {
            return Ok(self.max_file_size.max(HARD_MAX_CONTENT_BYTES));
        }
        Ok(self.max_file_size)
    }

    /// The content-dependent part of the verdict (steps 7 and 8), the same
    /// at every path: `content` holds at least the first
    /// [`SkipRules::content_probe_len`] bytes of a blob of `size` bytes.
    pub fn content_verdict(&self, size: u64, content: &[u8]) -> Verdict {
        let probe = &content[..content.len().min(self.binary_probe_len)];
        if probe.contains(&0) {
            return Verdict::PathOnly(SkipReason::Binary);
        }
        if size < LFS_POINTER_MAX_SIZE && content.starts_with(LFS_POINTER_PREFIX) {
            return Verdict::PathOnly(SkipReason::LfsPointer);
        }
        Verdict::Index
    }

    /// The full decision. `content` must hold the blob's bytes, or at least
    /// its first [`SkipRules::content_probe_len`] bytes; `size` is the full
    /// blob size.
    pub fn classify(&self, mode: EntryMode, size: u64, path: &[u8], content: &[u8]) -> Verdict {
        if let Some(v) = self.pre_classify(mode, size, path) {
            return v;
        }
        self.content_verdict(size, content)
    }

    /// A fingerprint of these rules: their parameters, the LFS constants,
    /// and the verdicts of a probe battery run through
    /// [`SkipRules::classify`] at every boundary (size limit, binary probe,
    /// LFS pointer size, symlinks, gitlinks, modes, non-UTF-8 paths). A
    /// change to the rules' logic changes a probe verdict and so this
    /// fingerprint. Part of every truth cache key and every index's
    /// provenance.
    ///
    /// The parameter string is written out by hand (not through `Debug`)
    /// so that it stays byte-identical to the one hashed before rules
    /// became configurable: [`SkipRules::LEGACY_D2`]'s fingerprint is
    /// pinned to the value every frozen artefact carries.
    pub fn fingerprint(&self) -> String {
        let r = self;
        let mut h = blake3::Hasher::new();
        h.update(
            format!(
                "SkipRules {{ max_file_size: {}, binary_probe_len: {} }}|{LFS_POINTER_MAX_SIZE}|",
                r.max_file_size, r.binary_probe_len
            )
            .as_bytes(),
        );
        h.update(LFS_POINTER_PREFIX);
        let max = r.max_file_size;
        let probe = r.binary_probe_len;
        let text = |n: usize| vec![b'a'; n];
        let nul_at = |n: usize, at: usize| {
            let mut v = vec![b'a'; n];
            v[at] = 0;
            v
        };
        let lfs = |n: usize| {
            let mut v = LFS_POINTER_PREFIX.to_vec();
            v.resize(n.max(v.len()), b'x');
            v
        };
        let probes: Vec<(EntryMode, u64, &[u8], Vec<u8>)> = vec![
            (EntryMode::Regular, max, b"a.txt", Vec::new()),
            (EntryMode::Regular, max + 1, b"a.txt", Vec::new()),
            (EntryMode::Executable, 3, b"x.sh", text(3)),
            (EntryMode::Regular, 0, b"empty", Vec::new()),
            (
                EntryMode::Regular,
                probe as u64,
                b"n",
                nul_at(probe, probe - 1),
            ),
            (
                EntryMode::Regular,
                probe as u64 + 1,
                b"n",
                nul_at(probe + 1, probe),
            ),
            (EntryMode::Regular, 100, b"lfs", lfs(100)),
            (EntryMode::Regular, 1023, b"lfs", lfs(1023)),
            (EntryMode::Regular, 1024, b"lfs", lfs(1024)),
            (EntryMode::Symlink, 8, b"link", b"target.x".to_vec()),
            (EntryMode::Gitlink, 0, b"sub", Vec::new()),
            (EntryMode::Tree, 0, b"dir", Vec::new()),
            (EntryMode::Other(0o100664), 3, b"odd", text(3)),
            (EntryMode::Regular, 3, b"bad-\xff", text(3)),
        ];
        for (mode, size, path, content) in &probes {
            let pre = r.pre_classify(*mode, *size, path);
            let v = r.classify(*mode, *size, path, content);
            h.update(format!("{mode}|{size}|{pre:?}|{v:?};").as_bytes());
        }
        // Rules with globs only (without, the input above is exactly the
        // pre-D42 one): the glob logic's version, the always ceiling and
        // both lists as written, length-prefixed so no two lists collide.
        if let Some(g) = &r.globs {
            h.update(
                format!("|content-globs-v1|always_ceiling={HARD_MAX_CONTENT_BYTES}").as_bytes(),
            );
            for (name, list) in [("always", &g.always), ("never", &g.never)] {
                h.update(format!("|{name}={}", list.len()).as_bytes());
                for p in list {
                    h.update(format!("|{}:", p.len()).as_bytes());
                    h.update(p.as_bytes());
                }
            }
        }
        h.finalize().to_hex().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: SkipRules = SkipRules::LEGACY_D2;

    fn reg(content: &[u8]) -> Verdict {
        R.classify(EntryMode::Regular, content.len() as u64, b"f.txt", content)
    }

    #[test]
    fn modes() {
        assert_eq!(EntryMode::from_octal("100644"), Some(EntryMode::Regular));
        assert_eq!(EntryMode::from_octal("160000"), Some(EntryMode::Gitlink));
        assert_eq!(
            EntryMode::from_octal("100664"),
            Some(EntryMode::Other(0o100664))
        );
        assert_eq!(EntryMode::Symlink.to_string(), "120000");
        assert_eq!(
            R.classify(EntryMode::Symlink, 5, b"l", b"a.txt"),
            Verdict::PathOnly(SkipReason::Symlink)
        );
        assert_eq!(
            R.pre_classify(EntryMode::Gitlink, 0, b"sub"),
            Some(Verdict::Skip(SkipReason::Submodule))
        );
        assert_eq!(
            R.pre_classify(EntryMode::Other(0o100664), 1, b"x"),
            Some(Verdict::Skip(SkipReason::UnsupportedMode))
        );
    }

    #[test]
    fn size_boundary() {
        let mib = 1u64 << 20;
        assert_eq!(R.pre_classify(EntryMode::Regular, mib, b"a"), None);
        assert_eq!(
            R.pre_classify(EntryMode::Regular, mib + 1, b"a"),
            Some(Verdict::PathOnly(SkipReason::TooLarge))
        );
    }

    #[test]
    fn binary_probe() {
        let mut v = vec![b'a'; 8191];
        v.push(0);
        assert_eq!(reg(&v), Verdict::PathOnly(SkipReason::Binary));
        let mut v = vec![b'a'; 8192];
        v.push(0);
        assert_eq!(reg(&v), Verdict::Index, "NUL after 8 KiB is not binary");
    }

    #[test]
    fn lfs_pointer() {
        let p = b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";
        assert_eq!(reg(p), Verdict::PathOnly(SkipReason::LfsPointer));
        assert_eq!(
            reg(b"see version https://git-lfs.github.com/spec/v1\n"),
            Verdict::Index
        );
    }

    #[test]
    fn non_utf8_path_and_empty() {
        assert_eq!(
            R.classify(EntryMode::Regular, 1, b"bad-\xff.txt", b"x"),
            Verdict::Skip(SkipReason::NonUtf8Path)
        );
        assert_eq!(reg(b""), Verdict::Index);
    }

    #[test]
    fn spec_round_trips_and_rejects_what_no_rules_produce() {
        for r in [
            SkipRules::LEGACY_D2,
            SkipRules::with_max_content_bytes(DEFAULT_MAX_CONTENT_BYTES).unwrap(),
            SkipRules::with_max_content_bytes(HARD_MAX_CONTENT_BYTES).unwrap(),
            globbed(&["**/*.lock"], &["vendor/**", "*.min.js"]),
        ] {
            let json = serde_json::to_string(&r.spec()).unwrap();
            let back: RulesSpec = serde_json::from_str(&json).unwrap();
            assert_eq!(SkipRules::from_spec(&back).unwrap(), r);
        }
        for bad in [
            RulesSpec {
                max_content_bytes: 0,
                binary_probe_len: BINARY_PROBE_LEN,
                always_index_content: vec![],
                never_index_content: vec![],
            },
            RulesSpec {
                max_content_bytes: HARD_MAX_CONTENT_BYTES + 1,
                binary_probe_len: BINARY_PROBE_LEN,
                always_index_content: vec![],
                never_index_content: vec![],
            },
            RulesSpec {
                max_content_bytes: 1 << 20,
                binary_probe_len: BINARY_PROBE_LEN,
                always_index_content: vec!["src/{a".into()],
                never_index_content: vec![],
            },
            RulesSpec {
                max_content_bytes: 1 << 20,
                binary_probe_len: 4096,
                always_index_content: vec![],
                never_index_content: vec![],
            },
        ] {
            assert!(SkipRules::from_spec(&bad).is_err(), "{bad:?}");
        }
        assert!(
            serde_json::from_str::<RulesSpec>(
                r#"{"max_content_bytes":1,"binary_probe_len":8192,"x":1}"#
            )
            .is_err()
        );
        // Rules without globs serialise exactly as before the glob lists.
        assert_eq!(
            serde_json::to_string(&SkipRules::LEGACY_D2.spec()).unwrap(),
            r#"{"max_content_bytes":1048576,"binary_probe_len":8192}"#
        );
    }

    fn globbed(always: &[&str], never: &[&str]) -> SkipRules {
        SkipRules::LEGACY_D2
            .with_globs(
                always.iter().map(|s| s.to_string()).collect(),
                never.iter().map(|s| s.to_string()).collect(),
            )
            .unwrap()
    }

    /// D42.3 precedence (design §5): never beats always; an always glob
    /// lifts the size check only (to [`HARD_MAX_CONTENT_BYTES`]), never the
    /// mode, path, binary or LFS rules.
    #[test]
    fn glob_precedence() {
        let r = globbed(&["big/**", "both/**", "lnk"], &["vendor/**", "both/**"]);
        let mib = 1u64 << 20;
        let over = mib + 1;
        let txt = |n: usize| vec![b'a'; n];
        let reg = |size: u64, path: &[u8]| r.classify(EntryMode::Regular, size, path, &txt(16));
        // never: path-only `excluded`, whatever the size.
        assert_eq!(
            reg(3, b"vendor/a.js"),
            Verdict::PathOnly(SkipReason::Excluded)
        );
        assert_eq!(
            reg(over, b"vendor/a.js"),
            Verdict::PathOnly(SkipReason::Excluded)
        );
        // Never beats always.
        assert_eq!(reg(3, b"both/a"), Verdict::PathOnly(SkipReason::Excluded));
        // always lifts the cap, up to the ceiling and no further.
        assert_eq!(reg(over, b"src/a"), Verdict::PathOnly(SkipReason::TooLarge));
        assert_eq!(reg(over, b"big/a"), Verdict::Index);
        assert_eq!(reg(HARD_MAX_CONTENT_BYTES, b"big/a"), Verdict::Index);
        assert_eq!(
            reg(HARD_MAX_CONTENT_BYTES + 1, b"big/a"),
            Verdict::PathOnly(SkipReason::TooLarge)
        );
        assert_eq!(r.max_effective_cap(), HARD_MAX_CONTENT_BYTES.max(mib));
        assert_eq!(SkipRules::LEGACY_D2.max_effective_cap(), mib);
        // always never lifts binary, LFS, modes or non-UTF-8 paths.
        let mut bin = txt(64);
        bin[3] = 0;
        assert_eq!(
            r.classify(EntryMode::Regular, 64, b"big/b", &bin),
            Verdict::PathOnly(SkipReason::Binary)
        );
        let lfs = b"version https://git-lfs.github.com/spec/v1\noid x\n";
        assert_eq!(
            r.classify(EntryMode::Regular, lfs.len() as u64, b"big/l", lfs),
            Verdict::PathOnly(SkipReason::LfsPointer)
        );
        assert_eq!(
            r.classify(EntryMode::Symlink, 3, b"lnk", b"abc"),
            Verdict::PathOnly(SkipReason::Symlink)
        );
        assert_eq!(
            r.pre_classify(EntryMode::Gitlink, 0, b"vendor/sub"),
            Some(Verdict::Skip(SkipReason::Submodule))
        );
        assert_eq!(
            r.pre_classify(EntryMode::Regular, 1, b"vendor/\xff"),
            Some(Verdict::Skip(SkipReason::NonUtf8Path))
        );
        // The content verdict does not depend on the path.
        assert_eq!(
            r.content_verdict(64, &bin),
            Verdict::PathOnly(SkipReason::Binary)
        );
        assert_eq!(r.content_verdict(16, &txt(16)), Verdict::Index);
    }

    /// Globs are part of the fingerprint (order and spelling included);
    /// empty lists are no globs at all, with the unchanged fingerprint.
    #[test]
    fn fingerprint_follows_the_globs() {
        let legacy = SkipRules::LEGACY_D2.fingerprint();
        assert_eq!(globbed(&[], &[]), SkipRules::LEGACY_D2);
        assert_eq!(globbed(&[], &[]).fingerprint(), legacy);
        let fps = [
            globbed(&["a/**"], &[]).fingerprint(),
            globbed(&[], &["a/**"]).fingerprint(),
            globbed(&["a/**", "b/**"], &[]).fingerprint(),
            globbed(&["b/**", "a/**"], &[]).fingerprint(),
            globbed(&["a/**b/**"], &[]).fingerprint(),
            legacy,
        ];
        let distinct: std::collections::HashSet<_> = fps.iter().collect();
        assert_eq!(distinct.len(), fps.len(), "{fps:?}");
        assert_eq!(
            globbed(&["a/**"], &["x"]).fingerprint(),
            globbed(&["a/**"], &["x"]).fingerprint()
        );
    }

    #[test]
    fn glob_lists_are_validated() {
        let r = SkipRules::LEGACY_D2;
        let e = r
            .clone()
            .with_globs(vec!["ok/**".into(), "src/{a".into()], vec![])
            .unwrap_err();
        assert!(
            matches!(&e, GlobListError::Pattern { list: "always_index_content", index: 1, pattern, .. } if pattern == "src/{a"),
            "{e}"
        );
        let many: Vec<String> = (0..=MAX_CONTENT_GLOBS)
            .map(|i| format!("d{i}/**"))
            .collect();
        assert!(matches!(
            r.clone().with_globs(vec![], many).unwrap_err(),
            GlobListError::TooMany {
                list: "never_index_content",
                count: 257
            }
        ));
        let max: Vec<String> = (0..MAX_CONTENT_GLOBS).map(|i| format!("d{i}/**")).collect();
        assert!(r.with_globs(vec![], max).is_ok());
    }

    /// D42.1: there is no trigram cap. A text file with far more than
    /// Zoekt's 20,000 distinct trigrams (here about 50,000, from a
    /// deterministic pseudo-random base-36 stream, as in a lockfile's
    /// hashes) is indexed.
    #[test]
    fn no_trigram_cap() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let alphabet = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let mut v = Vec::with_capacity(600_000);
        for i in 0..600_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.push(if i % 81 == 80 {
                b'\n'
            } else {
                alphabet[(x % 36) as usize]
            });
        }
        let distinct: std::collections::HashSet<&[u8]> = v.windows(3).collect();
        assert!(distinct.len() > 40_000, "{}", distinct.len());
        let d = SkipRules::with_max_content_bytes(DEFAULT_MAX_CONTENT_BYTES).unwrap();
        assert_eq!(
            d.classify(EntryMode::Regular, v.len() as u64, b"go.sum", &v),
            Verdict::Index
        );
    }

    #[test]
    fn cap_is_validated_and_bounded() {
        assert_eq!(SkipRules::with_max_content_bytes(0), Err(CapOutOfRange(0)));
        assert!(SkipRules::with_max_content_bytes(HARD_MAX_CONTENT_BYTES).is_ok());
        assert_eq!(
            SkipRules::with_max_content_bytes(HARD_MAX_CONTENT_BYTES + 1),
            Err(CapOutOfRange(HARD_MAX_CONTENT_BYTES + 1))
        );
        assert_eq!(DEFAULT_MAX_CONTENT_BYTES, 2_097_152);
        assert_eq!(
            SkipRules::with_max_content_bytes(1 << 20).unwrap(),
            SkipRules::LEGACY_D2
        );
    }

    #[test]
    fn size_boundary_at_two_mib() {
        let d = SkipRules::with_max_content_bytes(DEFAULT_MAX_CONTENT_BYTES).unwrap();
        let cap = DEFAULT_MAX_CONTENT_BYTES;
        assert_eq!(d.pre_classify(EntryMode::Regular, 1 << 20 | 1, b"a"), None);
        assert_eq!(d.pre_classify(EntryMode::Regular, cap, b"a"), None);
        assert_eq!(
            d.pre_classify(EntryMode::Regular, cap + 1, b"a"),
            Some(Verdict::PathOnly(SkipReason::TooLarge))
        );
    }

    /// Different caps give different fingerprints; equal rules, equal ones.
    #[test]
    fn fingerprint_follows_the_cap() {
        let two = SkipRules::with_max_content_bytes(DEFAULT_MAX_CONTENT_BYTES).unwrap();
        assert_ne!(two.fingerprint(), SkipRules::LEGACY_D2.fingerprint());
        assert_eq!(
            two.fingerprint(),
            SkipRules::with_max_content_bytes(2 << 20)
                .unwrap()
                .fingerprint()
        );
    }

    /// The fingerprint is part of every truth cache key and every index's
    /// provenance. A change here invalidates all of them, so it must be a
    /// deliberate rule change: update the pin in the same commit.
    #[test]
    fn legacy_d2_fingerprint_is_pinned() {
        assert_eq!(
            SkipRules::LEGACY_D2.fingerprint(),
            "d6e29726d1780111bdbfe267eb345762280c0757a10eb643e171fdb2b0c01d00"
        );
    }
}

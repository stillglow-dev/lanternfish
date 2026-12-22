//! Hits, hit sets and comparison utilities (decision D1).
//!
//! Hit identity is `(repo, ref_name, path, line_number)` and nothing else:
//! `line_text` is informational and ignored by equality, ordering, hashing
//! and diffs. The canonical order is lexicographic by bytes on that tuple.
//!
//! Hit files are JSON Lines, one [`Hit`] per line, in canonical order.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// The identity of a hit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HitKey {
    /// `RepoEntry::repo_id`.
    pub repo: String,
    /// Full ref name, e.g. `refs/heads/main`.
    pub ref_name: String,
    /// Path within the ref's tree, `/`-separated, no leading slash.
    pub path: String,
    /// 1-based line number.
    pub line_number: u64,
}

impl HitKey {
    /// The (repo, ref, path) group this hit belongs to.
    pub fn group(&self) -> GroupKey {
        GroupKey {
            repo: self.repo.clone(),
            ref_name: self.ref_name.clone(),
            path: self.path.clone(),
        }
    }
}

/// A file occurrence: the unit k counts under `collapse=none`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GroupKey {
    /// Repo id.
    pub repo: String,
    /// Full ref name.
    pub ref_name: String,
    /// Path.
    pub path: String,
}

/// One matching line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    /// `RepoEntry::repo_id`.
    pub repo: String,
    /// Full ref name, e.g. `refs/heads/main`.
    pub ref_name: String,
    /// Path within the tree, `/`-separated, no leading slash.
    pub path: String,
    /// 1-based line number.
    pub line_number: u64,
    /// The line without its `\n` (a trailing `\r` is kept), decoded as lossy
    /// UTF-8. Not part of the identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_text: Option<String>,
}

impl Hit {
    /// The identity of this hit.
    pub fn key(&self) -> HitKey {
        HitKey {
            repo: self.repo.clone(),
            ref_name: self.ref_name.clone(),
            path: self.path.clone(),
            line_number: self.line_number,
        }
    }

    fn tuple(&self) -> (&str, &str, &str, u64) {
        (&self.repo, &self.ref_name, &self.path, self.line_number)
    }
}

impl From<HitKey> for Hit {
    fn from(k: HitKey) -> Self {
        Hit {
            repo: k.repo,
            ref_name: k.ref_name,
            path: k.path,
            line_number: k.line_number,
            line_text: None,
        }
    }
}

impl PartialEq for Hit {
    fn eq(&self, other: &Self) -> bool {
        self.tuple() == other.tuple()
    }
}
impl Eq for Hit {}
impl Hash for Hit {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.tuple().hash(state);
    }
}
impl PartialOrd for Hit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Hit {
    fn cmp(&self, other: &Self) -> Ordering {
        self.tuple().cmp(&other.tuple())
    }
}

/// Iterate `(line_number, line)` over content: the canonical line split.
/// Lines end at `\n` (excluded); `\r` is kept; a final line without `\n`
/// counts; a trailing `\n` does not start an extra line; empty content has
/// no lines.
pub fn split_lines(content: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    let body = content.strip_suffix(b"\n").unwrap_or(content);
    let empty = content.is_empty();
    body.split(|&b| b == b'\n')
        .enumerate()
        .filter(move |_| !empty)
        .map(|(i, l)| (i as u64 + 1, l))
}

/// Whether `shown`, the lossy UTF-8 text of `raw` or its beginning, is not
/// `raw`'s own bytes: a byte that is not valid UTF-8 is shown as U+FFFD.
/// False when `raw` holds that character itself, and when its first
/// invalid byte lies past the end of `shown`.
pub fn is_lossy(raw: &[u8], shown: &str) -> bool {
    !raw.starts_with(shown.as_bytes())
}

/// A canonical, deduplicated set of hits (by identity). Keeps the first
/// `line_text` seen for each key. Equality compares identities only.
#[derive(Debug, Clone, Default)]
pub struct HitSet {
    hits: BTreeMap<HitKey, Option<String>>,
}

impl PartialEq for HitSet {
    fn eq(&self, other: &Self) -> bool {
        self.hits.len() == other.hits.len() && self.hits.keys().eq(other.hits.keys())
    }
}
impl Eq for HitSet {}

/// Difference between an expected (truth) and an actual hit set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitDiff {
    /// In expected, not in actual: **false negatives**.
    pub missing: Vec<HitKey>,
    /// In actual, not in expected: false positives.
    pub extra: Vec<HitKey>,
}

impl HitDiff {
    /// No missing and no extra hits.
    pub fn is_exact(&self) -> bool {
        self.missing.is_empty() && self.extra.is_empty()
    }
}

/// Result of checking a top-k answer against exhaustive truth.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopKCheck {
    /// Hits not in the truth.
    pub extra: Vec<HitKey>,
    /// Returned groups whose lines are not all present.
    pub incomplete_groups: Vec<GroupKey>,
    /// Groups returned.
    pub groups_returned: usize,
    /// `min(k, truth groups)`.
    pub groups_expected: usize,
}

impl TopKCheck {
    /// Sound: no extras, every returned group complete, and exactly
    /// `min(k, |truth groups|)` groups.
    pub fn is_sound(&self) -> bool {
        self.extra.is_empty()
            && self.incomplete_groups.is_empty()
            && self.groups_returned == self.groups_expected
    }
}

impl HitSet {
    /// Empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a hit; returns false if its key was already present.
    pub fn insert(&mut self, hit: Hit) -> bool {
        let text = hit.line_text.clone();
        match self.hits.entry(hit.key()) {
            std::collections::btree_map::Entry::Occupied(_) => false,
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(text);
                true
            }
        }
    }

    /// Number of hits.
    pub fn len(&self) -> usize {
        self.hits.len()
    }

    /// No hits.
    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }

    /// Membership by identity.
    pub fn contains(&self, key: &HitKey) -> bool {
        self.hits.contains_key(key)
    }

    /// Keys in canonical order.
    pub fn keys(&self) -> impl Iterator<Item = &HitKey> {
        self.hits.keys()
    }

    /// Hits in canonical order.
    pub fn iter(&self) -> impl Iterator<Item = Hit> + '_ {
        self.hits.iter().map(|(k, t)| Hit {
            line_text: t.clone(),
            ..Hit::from(k.clone())
        })
    }

    /// Hits as a canonically sorted vector.
    pub fn to_vec(&self) -> Vec<Hit> {
        self.iter().collect()
    }

    /// Distinct (repo, ref, path) groups with their line numbers.
    pub fn groups(&self) -> BTreeMap<GroupKey, BTreeSet<u64>> {
        let mut g: BTreeMap<GroupKey, BTreeSet<u64>> = BTreeMap::new();
        for k in self.hits.keys() {
            g.entry(k.group()).or_default().insert(k.line_number);
        }
        g
    }

    /// Compare `actual` against `expected` (truth).
    pub fn diff(expected: &HitSet, actual: &HitSet) -> HitDiff {
        HitDiff {
            missing: expected
                .keys()
                .filter(|k| !actual.contains(k))
                .cloned()
                .collect(),
            extra: actual
                .keys()
                .filter(|k| !expected.contains(k))
                .cloned()
                .collect(),
        }
    }

    /// Check a top-k answer (k counts groups, collapse=none) for soundness
    /// against exhaustive `truth`.
    pub fn check_topk(truth: &HitSet, actual: &HitSet, k: usize) -> TopKCheck {
        let truth_groups = truth.groups();
        let actual_groups = actual.groups();
        let incomplete_groups = actual_groups
            .iter()
            .filter(|(g, lines)| truth_groups.get(*g).is_some_and(|t| !t.is_subset(lines)))
            .map(|(g, _)| g.clone())
            .collect();
        TopKCheck {
            extra: actual
                .keys()
                .filter(|key| !truth.contains(key))
                .cloned()
                .collect(),
            incomplete_groups,
            groups_returned: actual_groups.len(),
            groups_expected: k.min(truth_groups.len()),
        }
    }

    /// Read a JSONL hit file.
    pub fn read_jsonl(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let f = std::fs::File::open(path).map_err(|e| Error::io(path, e))?;
        Self::read_jsonl_from(std::io::BufReader::new(f))
    }

    /// Read JSONL hits from any reader (blank lines ignored).
    pub fn read_jsonl_from(r: impl BufRead) -> Result<Self> {
        let mut set = HitSet::new();
        for line in r.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            set.insert(serde_json::from_str(&line)?);
        }
        Ok(set)
    }

    /// Write canonical JSONL to a file.
    pub fn write_jsonl(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let f = std::fs::File::create(path).map_err(|e| Error::io(path, e))?;
        let mut w = std::io::BufWriter::new(f);
        self.write_jsonl_to(&mut w)?;
        w.flush().map_err(|e| Error::io(path, e))
    }

    /// Write canonical JSONL to any writer.
    pub fn write_jsonl_to(&self, w: &mut impl Write) -> Result<()> {
        for h in self.iter() {
            serde_json::to_writer(&mut *w, &h)?;
            w.write_all(b"\n")?;
        }
        Ok(())
    }
}

impl FromIterator<Hit> for HitSet {
    fn from_iter<I: IntoIterator<Item = Hit>>(iter: I) -> Self {
        let mut s = HitSet::new();
        s.extend(iter);
        s
    }
}

impl Extend<Hit> for HitSet {
    fn extend<I: IntoIterator<Item = Hit>>(&mut self, iter: I) {
        for h in iter {
            self.insert(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(repo: &str, path: &str, line: u64, text: Option<&str>) -> Hit {
        Hit {
            repo: repo.into(),
            ref_name: "refs/heads/main".into(),
            path: path.into(),
            line_number: line,
            line_text: text.map(Into::into),
        }
    }

    #[test]
    fn identity_ignores_text() {
        assert_eq!(h("a", "p", 1, Some("x")), h("a", "p", 1, None));
        let s: HitSet = [h("a", "p", 1, Some("x")), h("a", "p", 1, None)]
            .into_iter()
            .collect();
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn canonical_order_and_diff() {
        let truth: HitSet = [
            h("b", "p", 1, None),
            h("a", "q", 2, None),
            h("a", "q", 10, None),
        ]
        .into_iter()
        .collect();
        let keys: Vec<_> = truth
            .keys()
            .map(|k| (k.repo.as_str(), k.line_number))
            .collect();
        assert_eq!(keys, vec![("a", 2), ("a", 10), ("b", 1)]);
        let actual: HitSet = [h("a", "q", 2, None), h("c", "z", 1, None)]
            .into_iter()
            .collect();
        let d = HitSet::diff(&truth, &actual);
        assert_eq!(d.missing.len(), 2);
        assert_eq!(d.extra.len(), 1);
        assert!(!d.is_exact());
        assert!(HitSet::diff(&truth, &truth).is_exact());
    }

    #[test]
    fn topk() {
        let truth: HitSet = [
            h("a", "p", 1, None),
            h("a", "p", 2, None),
            h("b", "q", 1, None),
        ]
        .into_iter()
        .collect();
        let good: HitSet = [h("a", "p", 1, None), h("a", "p", 2, None)]
            .into_iter()
            .collect();
        assert!(HitSet::check_topk(&truth, &good, 1).is_sound());
        let partial: HitSet = [h("a", "p", 1, None)].into_iter().collect();
        assert!(!HitSet::check_topk(&truth, &partial, 1).is_sound());
        assert!(HitSet::check_topk(&truth, &truth, 20).is_sound());
        assert!(!HitSet::check_topk(&truth, &good, 2).is_sound());
    }

    #[test]
    fn lines() {
        let l: Vec<_> = split_lines(b"a\r\nb\n\nc").collect();
        assert_eq!(l, vec![(1, &b"a\r"[..]), (2, b"b"), (3, b""), (4, b"c")]);
        assert_eq!(split_lines(b"x\n").count(), 1);
        assert_eq!(split_lines(b"").count(), 0);
        assert_eq!(split_lines(b"\n").collect::<Vec<_>>(), vec![(1, &b""[..])]);
    }

    #[test]
    fn jsonl_roundtrip() {
        let s: HitSet = [h("a", "p", 3, Some("x\r")), h("a", "p", 1, None)]
            .into_iter()
            .collect();
        let mut buf = Vec::new();
        s.write_jsonl_to(&mut buf).unwrap();
        let text = String::from_utf8(buf.clone()).unwrap();
        assert!(text.starts_with(
            r#"{"repo":"a","ref_name":"refs/heads/main","path":"p","line_number":1}"#
        ));
        let back = HitSet::read_jsonl_from(&buf[..]).unwrap();
        assert_eq!(back, s);
    }
}

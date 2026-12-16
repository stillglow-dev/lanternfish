//! Submodule pin facts (design `docs/design/build-facts.md` §4, as built
//! §14): where a gitlink's pinned commit sits among the **manifest-pinned**
//! refs of the submodule's own corpus repo.
//!
//! Build time (this module's [`compute`]) is the only place that touches
//! git, through `lanternfish_core::git` hardened helpers only (explicit
//! arguments, validated full commit ids, hooks off, cleared environment).
//! For every `(target repo, pinned commit)` it stores one row per related
//! manifest ref:
//! - `points_at`: the ref is pinned at the commit;
//! - `merged`: the ref's commit is an ancestor of the pin, with `distance`
//!   (`rev-list --count ref..pin`) stored on **every** merged tag, so the
//!   query-time choice among visible refs is a pure function with no git
//!   call and no stored "choice" a hidden ref could have shaped;
//! - `contains`: the pin is an ancestor of the ref's commit.
//!
//! Only the commits the manifest pins are compared, never the mirror's live
//! refs: a mirror ref the manifest does not list is visible to nobody and
//! must not shape any answer (§4.2).
//!
//! Query time ([`pin_out`]) keeps only the refs the caller sees. When no
//! visible ref reaches the commit (`points_at` / `contains`), a restricted
//! caller gets `not_on_visible_refs`, even if visible tags are its
//! ancestors (`merged` and its distance read history that may be present
//! only through hidden refs): whether the commit object is in the mirror can
//! depend on hidden refs having been fetched, so it is reported
//! (`commit_not_in_mirror` / `unreferenced_commit`) only to callers that
//! see every ref of the target by grant (`Visible::All`, `Visible::Only`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result};
use lanternfish_core::{GitRepo, Manifest};
use rusqlite::{Connection, params};
use serde::Serialize;

use crate::model::{Ecosystem, Resolution};
use crate::query::{Visible, cite};

/// Most distinct manifest-pinned commits of one target repo compared per
/// pin. Above it the target's pins are `not_computed` (`refs_capped`).
pub const MAX_PIN_COMMITS: usize = 4096;

/// Most branch names listed per pin (the total is always given).
pub const MAX_BRANCHES_LISTED: usize = 32;

/// How a manifest ref relates to a pinned commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Relation {
    /// The ref is pinned at the commit.
    PointsAt,
    /// The ref's commit is a strict ancestor of the pin.
    Merged,
    /// The pin is a strict ancestor of the ref's commit.
    Contains,
}

impl Relation {
    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Relation::PointsAt => "points_at",
            Relation::Merged => "merged",
            Relation::Contains => "contains",
        }
    }

    fn parse(s: &str) -> Option<Relation> {
        Some(match s {
            "points_at" => Relation::PointsAt,
            "merged" => Relation::Merged,
            "contains" => Relation::Contains,
            _ => return None,
        })
    }
}

/// Stored state of one `(target, commit)`.
pub mod state {
    /// The commit is a commit object of the target's mirror.
    pub const IN_MIRROR: &str = "in_mirror";
    /// `cat-file` finds no commit with that id in the target's mirror.
    pub const COMMIT_NOT_IN_MIRROR: &str = "commit_not_in_mirror";
    /// The target has more than [`super::MAX_PIN_COMMITS`] pinned commits.
    pub const REFS_CAPPED: &str = "refs_capped";
    /// The mirror could not be read, or the id is not a full commit id.
    pub const NOT_COMPUTED: &str = "not_computed";
}

/// One related manifest ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRef {
    /// Full ref name.
    pub ref_name: String,
    /// Relation to the pin.
    pub relation: Relation,
    /// `merged` tags: commits from the tag to the pin. `points_at`: 0.
    pub distance: Option<u64>,
}

/// What the build knows about one `(target, commit)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRecord {
    /// A [`state`] value.
    pub state: &'static str,
    /// Related manifest refs, by name then relation.
    pub refs: Vec<PinRef>,
}

/// Every pin of a corpus, keyed by `(target repo id, commit)`.
pub type Pins = BTreeMap<(String, String), PinRecord>;

/// The `(target repo, commit)` of every gitlink row that resolved to a
/// corpus repo.
pub fn wanted(corpus: &crate::Corpus) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for s in &corpus.snapshots {
        for d in &s.output.dependencies {
            if d.coordinate.ecosystem != Ecosystem::GitSubmodule {
                continue;
            }
            if let (Resolution::CrossRepo { repo_id, .. }, Some(c)) = (&d.target, &d.locked_version)
            {
                out.insert((repo_id.clone(), c.clone()));
            }
        }
    }
    out
}

/// Compute every pin of `corpus` against the manifest-pinned refs of each
/// target repo, reading the target mirrors read-only.
pub fn compute(manifest: &Manifest, corpus: &crate::Corpus) -> Pins {
    let mut by_target: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (t, c) in wanted(corpus) {
        by_target.entry(t).or_default().push(c);
    }
    let mut out = Pins::new();
    for (target, commits) in by_target {
        let entry = manifest.repos.iter().find(|r| r.repo_id == target);
        let records = match entry {
            Some(e) => target_pins(e, &commits),
            None => Err(anyhow::anyhow!("target not in the manifest")),
        };
        match records {
            Ok(rs) => {
                for (c, r) in commits.into_iter().zip(rs) {
                    out.insert((target.clone(), c), r);
                }
            }
            Err(e) => {
                eprintln!("pins: {target}: {e:#}");
                for c in commits {
                    out.insert(
                        (target.clone(), c),
                        PinRecord {
                            state: state::NOT_COMPUTED,
                            refs: Vec::new(),
                        },
                    );
                }
            }
        }
    }
    out
}

fn target_pins(e: &lanternfish_core::RepoEntry, commits: &[String]) -> Result<Vec<PinRecord>> {
    // Distinct pinned commits, each with the manifest refs pinned at it.
    let mut at: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for r in &e.refs {
        at.entry(r.commit.as_str())
            .or_default()
            .push(r.name.as_str());
    }
    if at.len() > MAX_PIN_COMMITS {
        return Ok(commits
            .iter()
            .map(|_| PinRecord {
                state: state::REFS_CAPPED,
                refs: Vec::new(),
            })
            .collect());
    }
    let git = GitRepo::open(&e.mirror_path).context("open target mirror")?;
    let hex = git.hash_algo().hex_len();
    let ok = |c: &str| c.len() == hex && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let mut out = Vec::with_capacity(commits.len());
    for c in commits {
        if !ok(c) {
            out.push(PinRecord {
                state: state::NOT_COMPUTED,
                refs: Vec::new(),
            });
            continue;
        }
        if !git.is_commit(c)? {
            out.push(PinRecord {
                state: state::COMMIT_NOT_IN_MIRROR,
                refs: Vec::new(),
            });
            continue;
        }
        let mut refs = Vec::new();
        for (rc, names) in &at {
            if !ok(rc) {
                continue;
            }
            let rel = if *rc == c.as_str() {
                Some(Relation::PointsAt)
            } else if !git.is_commit(rc)? {
                None
            } else if git.is_ancestor(rc, c)? {
                Some(Relation::Merged)
            } else if git.is_ancestor(c, rc)? {
                Some(Relation::Contains)
            } else {
                None
            };
            let Some(rel) = rel else { continue };
            let tagged = names.iter().any(|n| n.starts_with("refs/tags/"));
            let distance = match rel {
                Relation::PointsAt => Some(0),
                Relation::Merged if tagged => Some(git.count_between(rc, c)?),
                _ => None,
            };
            for n in names {
                refs.push(PinRef {
                    ref_name: (*n).to_string(),
                    relation: rel,
                    distance: distance.filter(|_| n.starts_with("refs/tags/")),
                });
            }
        }
        refs.sort_by(|a, b| (&a.ref_name, a.relation).cmp(&(&b.ref_name, b.relation)));
        out.push(PinRecord {
            state: state::IN_MIRROR,
            refs,
        });
    }
    Ok(out)
}

/// Write `pins` into a graph written by [`crate::store::write_conn`]:
/// `bf_pin` per gitlink dependency row, `bf_pin_ref` per `(target,
/// commit, ref)`, and `meta.bf_pins`.
pub fn write(conn: &Connection, pins: &Pins) -> Result<()> {
    let mut ins_ref = conn.prepare(
        "INSERT INTO bf_pin_ref(target_repo_id, commit_id, ref_name, relation, version_key, distance)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
    )?;
    for ((t, c), r) in pins {
        for p in &r.refs {
            ins_ref.execute(params![
                t,
                c,
                p.ref_name,
                p.relation.as_str(),
                p.distance.map(|d| d as i64)
            ])?;
        }
    }
    let mut rows = conn.prepare(
        "SELECT id, res_repo_id, locked_version FROM dependency
          WHERE ecosystem = ?1 AND res_kind = 'cross-repo' AND locked_version IS NOT NULL",
    )?;
    let deps: Vec<(i64, String, String)> = rows
        .query_map(params![Ecosystem::GitSubmodule.as_str()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut ins = conn.prepare(
        "INSERT INTO bf_pin(dependency_id, target_repo_id, commit_id, state) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (id, t, c) in deps {
        let st = pins
            .get(&(t.clone(), c.clone()))
            .map_or(state::NOT_COMPUTED, |r| r.state);
        ins.execute(params![id, t, c, st])?;
    }
    conn.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('bf_pins', '1')",
        [],
    )?;
    Ok(())
}

/// A pin as one caller sees it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PinOut {
    /// The pinned commit.
    pub commit: String,
    /// exact_tag | ancestor_tag | containing_tag | untagged_commit |
    /// not_on_visible_refs | unreferenced_commit | commit_not_in_mirror |
    /// not_computed.
    pub relation: String,
    /// A visible tag pinned at the commit (highest version first).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_tag: Option<String>,
    /// Without an exact tag: the highest-version visible tag that is an
    /// ancestor of the commit (`git describe`-like, by tag version, never
    /// by tag date).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ancestor_tag: Option<String>,
    /// Commits from `ancestor_tag` to the pin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance: Option<u64>,
    /// The lowest-version visible tag that contains the commit (the first
    /// release that carries this pin); may equal `exact_tag`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_containing_tag: Option<String>,
    /// Visible branches whose pinned tip contains the commit (up to
    /// [`MAX_BRANCHES_LISTED`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub containing_branches: Vec<String>,
    /// How many visible branches contain it.
    #[serde(skip_serializing_if = "is_zero")]
    pub containing_branches_total: usize,
    /// Publications of the target at the `exact_tag` snapshot (when that
    /// tag was extracted): "the superproject builds libfoo 1.4.2".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tag_publications: Vec<TagPublication>,
    /// Machine notes (`refs_capped`, `mirror_unreadable`, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// A publication at a pin's tag snapshot.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TagPublication {
    /// `<ecosystem>:<name>`.
    pub coordinate: String,
    /// Version at the tag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `repo@ref:path#Lline`.
    pub cite: String,
}

/// Whether the graph carries pin rows (`meta.bf_pins`).
pub fn has_pins(conn: &Connection) -> bool {
    conn.query_row("SELECT value FROM meta WHERE key = 'bf_pins'", [], |r| {
        r.get::<_, String>(0)
    })
    .is_ok()
}

/// Order key of a tag name: its numeric release (`refs/tags/v1.4.2`,
/// `release-1.4.2`, `lib/1.4.2` → 1.4.2, trailing zeros ignored), then a
/// class for the suffix, then the name. Tag suffixes are not semver
/// pre-releases as a rule: a pre-release word (`-rc1`, `-beta.2`, `a1`,
/// `-SNAPSHOT`, `-M3`) sorts before the plain release, anything else (a
/// variant such as `-docking`, a letter fix such as `b`) after it. A name
/// with no numeric release sorts after every one that has one.
fn tag_key(name: &str) -> Option<(Vec<u64>, u8, String)> {
    let short = name.strip_prefix("refs/tags/").unwrap_or(name);
    let tail = short.rsplit('/').next().unwrap_or(short);
    // From the first digit that starts a segment (`v1`, `release-1`).
    let start = tail.char_indices().find(|&(i, c)| {
        c.is_ascii_digit()
            && (i == 0
                || matches!(&tail[..i], "v" | "V")
                || tail[..i].trim_end_matches(['v', 'V']).ends_with(['-', '_']))
    })?;
    let rest = &tail[start.0..];
    let mut nums = Vec::new();
    let mut i = 0;
    let b = rest.as_bytes();
    loop {
        let j = i + b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
        if j == i || j - i > 18 || nums.len() >= 8 {
            break;
        }
        nums.push(rest[i..j].parse().ok()?);
        i = j;
        if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
            i += 1;
        } else {
            break;
        }
    }
    if nums.is_empty() {
        return None;
    }
    while nums.len() > 1 && nums.last() == Some(&0) {
        nums.pop();
    }
    let suffix = rest[i..]
        .trim_start_matches(['-', '.', '_', '+'])
        .to_ascii_lowercase();
    let pre_word = [
        "alpha",
        "beta",
        "rc",
        "pre",
        "preview",
        "dev",
        "snapshot",
        "milestone",
    ];
    let class = if suffix.is_empty() {
        1
    } else if pre_word.iter().any(|w| suffix.starts_with(w))
        || (suffix.len() > 1
            && matches!(suffix.as_bytes()[0], b'a' | b'b' | b'm')
            && suffix[1..].bytes().all(|c| c.is_ascii_digit()))
    {
        0
    } else {
        2
    };
    Some((nums, class, short.to_string()))
}

fn by_version_desc(a: &&str, b: &&str) -> std::cmp::Ordering {
    match (tag_key(a), tag_key(b)) {
        (Some(x), Some(y)) => y.0.cmp(&x.0).then(y.1.cmp(&x.1)).then_with(|| a.cmp(b)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

fn by_version_asc(a: &&str, b: &&str) -> std::cmp::Ordering {
    match (tag_key(a), tag_key(b)) {
        (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.cmp(b)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

/// The pin of gitlink dependency row `dep_id` (to `target` at `commit`) as
/// `vis` sees it. The caller has already checked that `target` is visible
/// (a hidden target reads as an external submodule and gets no pin).
pub fn pin_out(
    conn: &Connection,
    dep_id: i64,
    target: &str,
    commit: &str,
    vis: &Visible,
) -> Result<PinOut> {
    let mut out = PinOut {
        commit: commit.to_string(),
        relation: state::NOT_COMPUTED.into(),
        exact_tag: None,
        ancestor_tag: None,
        distance: None,
        first_containing_tag: None,
        containing_branches: Vec::new(),
        containing_branches_total: 0,
        tag_publications: Vec::new(),
        notes: Vec::new(),
    };
    if !has_pins(conn) {
        return Ok(out);
    }
    let mut st = conn.prepare_cached("SELECT state FROM bf_pin WHERE dependency_id = ?1")?;
    let stored: Option<String> = st
        .query_row(params![dep_id], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    let Some(stored) = stored else {
        return Ok(out);
    };
    match stored.as_str() {
        state::IN_MIRROR | state::COMMIT_NOT_IN_MIRROR => {}
        state::REFS_CAPPED => {
            out.notes.push("refs_capped".into());
            return Ok(out);
        }
        _ => {
            out.notes.push("mirror_unreadable".into());
            return Ok(out);
        }
    }
    let mut st = conn.prepare_cached(
        "SELECT ref_name, relation, distance FROM bf_pin_ref
          WHERE target_repo_id = ?1 AND commit_id = ?2 ORDER BY ref_name, relation",
    )?;
    let rows: Vec<(String, String, Option<i64>)> = st
        .query_map(params![target, commit], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut rel: HashMap<&str, (Relation, Option<u64>)> = HashMap::new();
    for (name, r, d) in &rows {
        if !vis.sees_ref(target, name) {
            continue;
        }
        if let Some(r) = Relation::parse(r) {
            rel.insert(name.as_str(), (r, d.and_then(|d| u64::try_from(d).ok())));
        }
    }
    // `merged` (a visible ref is an ancestor of the pin) and its distance
    // read the pin's own history. Unless a visible ref also reaches the pin
    // (`points_at` / `contains`), that history may exist in the mirror only
    // because a hidden ref was fetched, so a restricted caller gets none of
    // it: the same answer as "not fetched" or "dangling".
    if matches!(vis, Visible::Refs(_))
        && !rel
            .values()
            .any(|(r, _)| matches!(r, Relation::PointsAt | Relation::Contains))
    {
        rel.clear();
    }
    let tags = |want: &[Relation]| -> Vec<&str> {
        rel.iter()
            .filter(|(n, (r, _))| n.starts_with("refs/tags/") && want.contains(r))
            .map(|(n, _)| *n)
            .collect()
    };
    let mut exact = tags(&[Relation::PointsAt]);
    exact.sort_by(by_version_desc);
    let mut merged = tags(&[Relation::Merged]);
    merged.sort_by(|a, b| {
        by_version_desc(a, b).then_with(|| {
            rel[a]
                .1
                .unwrap_or(u64::MAX)
                .cmp(&rel[b].1.unwrap_or(u64::MAX))
        })
    });
    let mut containing = tags(&[Relation::PointsAt, Relation::Contains]);
    containing.sort_by(by_version_asc);
    let mut branches: Vec<&str> = rel
        .iter()
        .filter(|(n, (r, _))| {
            !n.starts_with("refs/tags/") && matches!(r, Relation::PointsAt | Relation::Contains)
        })
        .map(|(n, _)| *n)
        .collect();
    branches.sort_unstable();
    out.exact_tag = exact.first().map(|s| s.to_string());
    if out.exact_tag.is_none()
        && let Some(t) = merged.first()
    {
        out.ancestor_tag = Some(t.to_string());
        out.distance = rel[t].1;
        if out.distance.is_none() {
            out.notes.push("distance_not_computed".into());
        }
    }
    out.first_containing_tag = containing.first().map(|s| s.to_string());
    out.containing_branches_total = branches.len();
    out.containing_branches = branches
        .iter()
        .take(MAX_BRANCHES_LISTED)
        .map(|s| s.to_string())
        .collect();
    out.relation = if out.exact_tag.is_some() {
        "exact_tag"
    } else if out.ancestor_tag.is_some() {
        "ancestor_tag"
    } else if out.first_containing_tag.is_some() {
        "containing_tag"
    } else if !rel.is_empty() {
        "untagged_commit"
    } else if matches!(vis, Visible::Refs(_)) {
        // Whether the object is in the mirror may depend on hidden refs.
        "not_on_visible_refs"
    } else if stored == state::COMMIT_NOT_IN_MIRROR {
        state::COMMIT_NOT_IN_MIRROR
    } else {
        "unreferenced_commit"
    }
    .to_string();
    if let Some(tag) = &out.exact_tag {
        let mut st = conn.prepare_cached(
            "SELECT p.ecosystem, p.name, p.version, p.path, p.line FROM publication p
               JOIN snapshot s ON s.id = p.snapshot_id
              WHERE s.repo_id = ?1 AND s.ref_name = ?2 AND p.indexed = 1
              ORDER BY p.ecosystem, p.name, p.path",
        )?;
        out.tag_publications = st
            .query_map(params![target, tag], |r| {
                let eco: String = r.get(0)?;
                let name: String = r.get(1)?;
                let path: String = r.get(3)?;
                let line: Option<u32> = r.get(4)?;
                Ok(TagPublication {
                    coordinate: format!("{eco}:{name}"),
                    version: r.get(2)?,
                    cite: cite(target, tag, &path, line),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_order_is_by_version_then_unparsed() {
        let mut v = vec![
            "refs/tags/v1.10.0",
            "refs/tags/nightly",
            "refs/tags/v1.9.0",
            "refs/tags/release-2.0",
        ];
        v.sort_by(by_version_desc);
        assert_eq!(
            v,
            [
                "refs/tags/release-2.0",
                "refs/tags/v1.10.0",
                "refs/tags/v1.9.0",
                "refs/tags/nightly"
            ]
        );
        v.sort_by(by_version_asc);
        assert_eq!(v[0], "refs/tags/v1.9.0");
        assert_eq!(v[3], "refs/tags/nightly");
        // Suffixes: pre-release words before the release, variants and
        // letter fixes after it (imgui's v1.92.9 / v1.92.9b / -docking).
        let mut v = vec![
            "refs/tags/v1.92.9b",
            "refs/tags/v1.92.9-docking",
            "refs/tags/v1.92.9",
            "refs/tags/v1.92.9-rc1",
            "refs/tags/v1.93.0",
            "refs/tags/2.0b1",
            "refs/tags/v1.92.10",
        ];
        v.sort_by(by_version_asc);
        assert_eq!(
            v,
            [
                "refs/tags/v1.92.9-rc1",
                "refs/tags/v1.92.9",
                "refs/tags/v1.92.9-docking",
                "refs/tags/v1.92.9b",
                "refs/tags/v1.92.10",
                "refs/tags/v1.93.0",
                "refs/tags/2.0b1",
            ]
        );
        assert_eq!(tag_key("refs/tags/v1.4.0").unwrap().0, [1, 4]);
        assert!(tag_key("refs/tags/nightly").is_none());
        assert!(tag_key("refs/tags/abc1.2").is_none());
    }
}

//! Submodule pin facts (design `docs/design/build-facts.md` §4, as built
//! §14): where a gitlink's pinned commit sits among the **manifest-pinned**
//! refs of the submodule's own corpus repo.
//!
//! Build time (this module's [`write`]) is the only place that touches
//! git, through `lanternfish_core::git` hardened helpers only (explicit
//! arguments, validated full commit ids, hooks off, cleared environment).
//! For every `(target repo, pinned commit)` it stores one row per related
//! manifest ref:
//! - `points_at`: the ref is pinned at the commit;
//! - `merged`: the ref's commit is an ancestor of the pin, with `distance`
//!   (`rev-list --count ref..pin`) stored on **every** merged tag, so the
//!   query-time choice among visible refs is a pure function with no git
//!   call and no stored "choice" a hidden ref could have shaped;
//! - `contains`: the pin is an ancestor of the ref's commit;
//! - `unread`: the ref's history has a gap or cannot be read, and the pin is not
//!   in what is known of it;
//! - `pin_unread`: the pin's has or cannot, and the ref is not in what is known
//!   of it.
//!
//! A history cannot be read if git fails at one of its commits or if it has too
//! many ([`MAX_HISTORY`]).
//! So each row follows from the pin and this one ref: no other ref decides on
//! it, as some may be hidden from who asks, and there is no limit on the number
//! of refs.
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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use lanternfish_core::git::{MAX_HISTORY, Ways};
use lanternfish_core::{GitRepo, Manifest, RefEntry};
use rusqlite::{Connection, params};
use serde::Serialize;

use crate::model::{Ecosystem, Resolution};
use crate::query::{Visible, cite};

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
    /// The ref's history is not known to its end, and the pin is not in the rest:
    /// whether the ref contains it is open. A ref can also be `Merged`.
    Unread,
    /// The ref's history is known and does not have the pin; that of the pin is
    /// not known to its end, so whether it has the ref is open.
    PinUnread,
}

impl Relation {
    /// Stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Relation::PointsAt => "points_at",
            Relation::Merged => "merged",
            Relation::Contains => "contains",
            Relation::Unread => "unread",
            Relation::PinUnread => "pin_unread",
        }
    }

    fn parse(s: &str) -> Option<Relation> {
        Some(match s {
            "points_at" => Relation::PointsAt,
            "merged" => Relation::Merged,
            "contains" => Relation::Contains,
            "unread" => Relation::Unread,
            "pin_unread" => Relation::PinUnread,
            _ => return None,
        })
    }
}

/// Stored state of one `(target, commit)`.
pub mod state {
    /// The commit is a commit object of the target's mirror.
    pub const IN_MIRROR: &str = "in_mirror";
    /// No commit with that id can be read in the target's mirror.
    pub const COMMIT_NOT_IN_MIRROR: &str = "commit_not_in_mirror";
    /// Git does not say whether the mirror has the commit.
    pub const COMMIT_UNREAD: &str = "commit_unread";
    /// The mirror could not be read at all, or the id is not a full commit id.
    pub const NOT_COMPUTED: &str = "not_computed";
}

/// One related manifest ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRef {
    /// Full ref name.
    pub ref_name: String,
    /// Relation to the pin.
    pub relation: Relation,
    /// `merged` tags: commits from the tag to the pin, if that is known.
    /// `points_at`: 0.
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

/// The repos that rows by URL stand for, and the commits these rows pin: once
/// each, however many rows and repos there are.
type Wanted<'a> = (Vec<&'a str>, BTreeSet<&'a str>);

/// What the gitlink rows of a corpus pin, by the clone URL that they name. Any
/// repo with that URL can be the one that a caller sees ([`crate::query`]).
fn wanted(corpus: &crate::Corpus) -> Vec<Wanted<'_>> {
    let mut by_repo: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for s in &corpus.snapshots {
        for d in &s.output.dependencies {
            if d.coordinate.ecosystem != Ecosystem::GitSubmodule {
                continue;
            }
            if let (Resolution::CrossRepo { repo_id, .. }, Some(c)) = (&d.target, &d.locked_version)
            {
                by_repo.entry(repo_id).or_default().insert(c);
            }
        }
    }
    // A row holds the first repo of its URL.
    let by_url = crate::resolve::repos_by_url(&corpus.repos);
    let mut of_first: HashMap<&str, Vec<&str>> = HashMap::new();
    for of in by_url.values() {
        let of: Vec<&str> = of
            .iter()
            .filter_map(|&i| corpus.repos.get(i))
            .map(|r| r.repo_id.as_str())
            .collect();
        if let Some(&first) = of.first() {
            of_first.insert(first, of);
        }
    }
    by_repo
        .into_iter()
        .map(|(first, commits)| {
            let of = of_first.remove(first).unwrap_or_else(|| vec![first]);
            (of, commits)
        })
        .collect()
}

/// The pins of one target, of which each record is made when it is asked for:
/// with many refs all of them together are large.
struct Pins<'a> {
    /// Distinct commits of the refs, each with the names of the refs at it.
    at: BTreeMap<&'a str, Vec<&'a str>>,
    commits: &'a [&'a str],
    /// Digits of a full commit id.
    hex: usize,
    ways: Ways,
}

/// What `commits` are in one target.
fn target_pins<'a>(e: &'a lanternfish_core::RepoEntry, commits: &'a [&'a str]) -> Result<Pins<'a>> {
    let git = GitRepo::open(&e.mirror_path).context("open target mirror")?;
    let pins = pins_in(&git, &e.refs, commits, MAX_HISTORY);
    // For who builds the graph; no answer has it.
    if let Some(trouble) = pins.trouble() {
        eprintln!("pins: {}: {trouble}", e.repo_id);
    }
    Ok(pins)
}

/// What `commits` are to `refs`, by histories of at most `max` commits.
fn pins_in<'a>(
    git: &GitRepo,
    refs: &'a [RefEntry],
    commits: &'a [&'a str],
    max: usize,
) -> Pins<'a> {
    let mut at: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for r in refs {
        at.entry(r.commit.as_str())
            .or_default()
            .push(r.name.as_str());
    }
    let tips: Vec<&str> = at.keys().copied().collect();
    let ways = git.ways_between(&tips, commits, max);
    Pins {
        at,
        commits,
        hex: git.hash_algo().hex_len(),
        ways,
    }
}

impl Pins<'_> {
    /// The record of the `i`th commit.
    fn record(&self, i: usize) -> PinRecord {
        let c = self.commits[i];
        let digits = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        if c.len() != self.hex || !c.bytes().all(digits) {
            return PinRecord {
                state: state::NOT_COMPUTED,
                refs: Vec::new(),
            };
        }
        let (of_refs, of_pins) = (&self.ways.of_refs, &self.ways.of_pins);
        let there = self.ways.pins[i];
        let mut refs = Vec::new();
        for (n, (rc, names)) in self.at.iter().enumerate() {
            let related = if there != Some(true) {
                None
            } else if *rc == c {
                Some((Relation::PointsAt, Some(0)))
            } else if of_pins.has(i, n) {
                // Every commit of an ancestor is one of the pin. With a gap one
                // that both have can look like one of the pin alone; and git may
                // have given up at the ref by itself, and not at the pin.
                let sure = of_pins.is_whole(i) && of_refs.is_whole(n);
                let distance = sure.then(|| of_pins.len(i) - of_refs.len(n));
                Some((Relation::Merged, distance))
            } else if of_refs.has(n, i) {
                Some((Relation::Contains, None))
            } else {
                None
            };
            // Whether a ref is unread is said by the same rule for a pin that is
            // not in the mirror: that it is not is not for everyone to know.
            let contains = matches!(related, Some((Relation::PointsAt | Relation::Contains, _)));
            let doubt = if !of_refs.is_whole(n) && !contains {
                Some(Relation::Unread)
            } else if there != Some(false) && related.is_none() && !of_pins.is_whole(i) {
                Some(Relation::PinUnread)
            } else {
                None
            };
            for (relation, distance) in related.into_iter().chain(doubt.map(|d| (d, None))) {
                refs.extend(names.iter().map(|n| PinRef {
                    ref_name: (*n).to_string(),
                    relation,
                    distance: distance.filter(|_| n.starts_with("refs/tags/")),
                }));
            }
        }
        refs.sort_by(|a, b| (&a.ref_name, a.relation).cmp(&(&b.ref_name, b.relation)));
        PinRecord {
            state: match there {
                Some(true) => state::IN_MIRROR,
                Some(false) => state::COMMIT_NOT_IN_MIRROR,
                None => state::COMMIT_UNREAD,
            },
            refs,
        }
    }

    /// What could not be read, in words for who builds the graph.
    fn trouble(&self) -> Option<String> {
        let why = self.ways.trouble.as_ref();
        let why = why.map_or(String::new(), |e| format!(": {e}"));
        let bad = self.at.values().enumerate();
        let bad: Vec<&str> = bad
            .filter(|(n, _)| !self.ways.of_refs.is_whole(*n))
            .map(|(_, names)| names[0])
            .collect();
        let pin = |i: &usize| self.ways.pins[*i] != Some(false) && !self.ways.of_pins.is_whole(*i);
        let pins = (0..self.commits.len()).filter(pin).count();
        if bad.is_empty() && pins == 0 {
            return None;
        }
        let first = bad
            .first()
            .map_or(String::new(), |r| format!(", first {r}"));
        Some(format!(
            "commits are missing or cannot be read in the history of {pins} pins and of {} \
             commits that refs are at{first}{why}",
            bad.len()
        ))
    }

    #[cfg(test)]
    fn records(&self) -> Vec<PinRecord> {
        (0..self.commits.len()).map(|i| self.record(i)).collect()
    }
}

/// Compute every pin of `corpus` against the manifest-pinned refs of each repo
/// that has the clone URL it names, reading the mirrors read-only, and write
/// them into a graph written by [`crate::store::write_conn`]: `bf_pin` per
/// `(target, commit)`, `bf_pin_ref` per `(target, commit, ref)`, and
/// `meta.bf_pins`. The rows of one pin are written before those of the next are
/// made. Gives the number of `(target, commit)` pairs.
pub fn write(conn: &Connection, manifest: &Manifest, corpus: &crate::Corpus) -> Result<usize> {
    let tx = conn.unchecked_transaction()?;
    let mut pairs = 0;
    {
        let mut ins =
            tx.prepare("INSERT INTO bf_pin(target_repo_id, commit_id, state) VALUES (?1, ?2, ?3)")?;
        let mut ins_ref = tx.prepare(
            "INSERT INTO bf_pin_ref(target_repo_id, commit_id, ref_name, relation, version_key, distance)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
        )?;
        let entries: HashMap<&str, &lanternfish_core::RepoEntry> = manifest
            .repos
            .iter()
            .map(|r| (r.repo_id.as_str(), r))
            .collect();
        for (targets, commits) in wanted(corpus) {
            let commits: Vec<&str> = commits.into_iter().collect();
            for target in targets {
                let pins = match entries.get(target) {
                    Some(e) => target_pins(e, &commits),
                    None => Err(anyhow::anyhow!("target not in the manifest")),
                };
                if let Err(e) = &pins {
                    eprintln!("pins: {target}: {e:#}");
                }
                for (i, c) in commits.iter().enumerate() {
                    let r = match &pins {
                        Ok(pins) => pins.record(i),
                        Err(_) => PinRecord {
                            state: state::NOT_COMPUTED,
                            refs: Vec::new(),
                        },
                    };
                    pairs += 1;
                    ins.execute(params![target, c, r.state])?;
                    for p in &r.refs {
                        ins_ref.execute(params![
                            target,
                            c,
                            p.ref_name,
                            p.relation.as_str(),
                            p.distance.map(|d| d as i64)
                        ])?;
                    }
                }
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('bf_pins', '1')",
            [],
        )?;
    }
    tx.commit()?;
    Ok(pairs)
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
    /// Machine notes (`mirror_unreadable`, `distance_not_computed`).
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

/// The pin of a gitlink to `target` at `commit` as `vis` sees it. The caller has already checked that `target` is visible
/// (a hidden target reads as an external submodule and gets no pin).
pub fn pin_out(conn: &Connection, target: &str, commit: &str, vis: &Visible) -> Result<PinOut> {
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
    let mut st = conn
        .prepare_cached("SELECT state FROM bf_pin WHERE target_repo_id = ?1 AND commit_id = ?2")?;
    let stored: Option<String> = st
        .query_row(params![target, commit], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    let Some(stored) = stored else {
        return Ok(out);
    };
    match stored.as_str() {
        state::IN_MIRROR | state::COMMIT_NOT_IN_MIRROR | state::COMMIT_UNREAD => {}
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
    // The refs the caller sees that could not be read to their end, and whether
    // the pin's own history leaves one of them open.
    let mut unread: HashSet<&str> = HashSet::new();
    let mut pin_unread = stored == state::COMMIT_UNREAD;
    for (name, r, d) in &rows {
        if !vis.sees_ref(target, name) {
            continue;
        }
        match Relation::parse(r) {
            Some(Relation::Unread) => {
                unread.insert(name);
            }
            Some(Relation::PinUnread) => pin_unread = true,
            Some(r) => {
                rel.insert(name, (r, d.and_then(|d| u64::try_from(d).ok())));
            }
            None => {}
        }
    }
    // `merged` (a visible ref is an ancestor of the pin) and its distance
    // read the pin's own history. Unless a visible ref also reaches the pin
    // (`points_at` / `contains`), that history may exist in the mirror only
    // because a hidden ref was fetched, so a restricted caller gets none of
    // it: the same answer as "not fetched" or "dangling". That a ref could not
    // be read is then told by this ref alone, whatever it is to the pin.
    if matches!(vis, Visible::Refs(_))
        && !rel
            .values()
            .any(|(r, _)| matches!(r, Relation::PointsAt | Relation::Contains))
    {
        rel.clear();
        pin_unread = false;
    }
    if pin_unread || unread.iter().any(|n| !rel.contains_key(n)) {
        out.notes.push("mirror_unreadable".into());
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
    } else if stored == state::COMMIT_UNREAD {
        state::NOT_COMPUTED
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

    /// A pin of which git does not say whether it is there: who sees all is told
    /// that it is not known, whatever refs there are; who sees some refs is told
    /// what they are told of a pin that is not there.
    #[test]
    fn a_pin_that_cannot_be_read_is_not_told_to_be_absent() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT, value TEXT);
             INSERT INTO meta VALUES ('bf_pins', '1');
             CREATE TABLE bf_pin(target_repo_id TEXT, commit_id TEXT, state TEXT);
             CREATE TABLE bf_pin_ref(target_repo_id TEXT, commit_id TEXT, ref_name TEXT,
                                     relation TEXT, distance INTEGER);",
        )
        .unwrap();
        // No refs; one that is whole; one that is not either.
        for (target, whole, unread) in [("a", 0, 0), ("b", 1, 0), ("c", 0, 1), ("d", 1, 1)] {
            for (commit, state) in [
                ("odd", state::COMMIT_UNREAD),
                ("not", state::COMMIT_NOT_IN_MIRROR),
            ] {
                let sql = "INSERT INTO bf_pin VALUES (?1, ?2, ?3)";
                conn.execute(sql, params![target, commit, state]).unwrap();
                let put = |name: &str, relation: Relation| {
                    let sql = "INSERT INTO bf_pin_ref VALUES (?1, ?2, ?3, ?4, NULL)";
                    conn.execute(sql, params![target, commit, name, relation.as_str()])
                        .unwrap();
                };
                if whole == 1 && commit == "odd" {
                    put("refs/tags/v1", Relation::PinUnread);
                }
                if unread == 1 {
                    put("refs/tags/v2", Relation::Unread);
                }
            }
            let told = |commit: &str, vis: &Visible| {
                let pin = pin_out(&conn, target, commit, vis).unwrap();
                (pin.relation, pin.notes)
            };
            let note = vec!["mirror_unreadable".to_string()];
            for vis in [
                Visible::All,
                Visible::Only(std::iter::once(target.to_string()).collect()),
            ] {
                let odd = ("not_computed".to_string(), note.clone());
                assert_eq!(told("odd", &vis), odd, "{target}");
                assert_eq!(told("not", &vis).0, "commit_not_in_mirror", "{target}");
            }
            for seen in [vec!["v1"], vec!["v2"], vec!["v1", "v2"]] {
                let refs = seen
                    .iter()
                    .map(|r| (target.to_string(), format!("refs/tags/{r}")));
                let vis = Visible::Refs(refs.collect());
                let odd = told("odd", &vis);
                assert_eq!(odd, told("not", &vis), "{target} {seen:?}");
                assert_eq!(odd.0, "not_on_visible_refs");
                let notes = unread == 1 && seen.contains(&"v2");
                assert_eq!(odd.1.len(), usize::from(notes), "{target} {seen:?}");
            }
        }
    }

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

    /// The records are what git says when it is asked about each pair: with
    /// merges, roots of their own, refs and pins at one commit, tags and
    /// branches, a pin that is not there, a shallow mirror and a replaced
    /// commit; for few pairs and for many.
    #[test]
    fn pins_and_refs_are_related_as_git_says_of_each_pair() {
        use lanternfish_core::git::hardened_git;
        let dir = std::env::temp_dir().join(format!("lf-pins-ways-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut init = hardened_git();
        init.args(["init", "-q", "--bare"]).arg(&dir);
        assert!(init.status().unwrap().success());
        let git = GitRepo::open(&dir).unwrap();
        let run = |args: &[&str]| {
            let mut cmd = git.command();
            for who in ["AUTHOR", "COMMITTER"] {
                cmd.env(format!("GIT_{who}_NAME"), "t")
                    .env(format!("GIT_{who}_EMAIL"), "t@example.test")
                    .env(format!("GIT_{who}_DATE"), "@1000 +0000");
            }
            let out = cmd.args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let tree = run(&["mktree"]);
        let mut all: Vec<String> = Vec::new();
        for n in 0..40usize {
            let parents: Vec<usize> = match n {
                0 | 11 | 30 => vec![],
                _ if n % 7 == 0 => vec![n - 1, n / 2, n / 3],
                _ if n % 5 == 0 => vec![n - 1, n / 2],
                _ if n % 4 == 0 => vec![n - 3],
                _ => vec![n - 1],
            };
            let text = format!("c{n}");
            let mut args = vec!["commit-tree", &tree, "-m", &text];
            for p in parents {
                args.extend(["-p", all[p].as_str()]);
            }
            let id = run(&args);
            all.push(id);
        }
        let mut refs = Vec::new();
        for n in (0..40).step_by(3) {
            for name in [format!("refs/tags/v{n}"), format!("refs/heads/b{n}")] {
                if n % 2 == 0 || name.starts_with("refs/tags/") {
                    refs.push(lanternfish_core::RefEntry {
                        name,
                        commit: all[n].clone(),
                        root_tree: tree.clone(),
                    });
                }
            }
        }
        let entry = lanternfish_core::RepoEntry {
            repo_id: "r".into(),
            host: "example.test".into(),
            clone_url: "https://example.test/r".into(),
            mirror_path: dir.clone(),
            hash_algo: lanternfish_core::HashAlgo::Sha1,
            default_branch: "refs/heads/b0".into(),
            refs,
        };
        let one = run(&["commit-tree", &tree, "-m", "apart"]);
        let apart = run(&["commit-tree", &tree, "-m", "on it", "-p", &one]);
        let absent = "ab".repeat(20);
        let mut pins: Vec<&str> = all.iter().map(String::as_str).collect();
        pins.push(&absent);
        let by_pair = |c: &str| {
            let mut refs = Vec::new();
            let there = git.is_commit(c).unwrap();
            for r in entry.refs.iter().filter(|_| there) {
                let (rc, tag) = (r.commit.as_str(), r.name.starts_with("refs/tags/"));
                let (relation, distance) = if rc == c {
                    (Relation::PointsAt, Some(0))
                } else if git.is_ancestor(rc, c).unwrap() {
                    (Relation::Merged, Some(git.count_between(rc, c).unwrap()))
                } else if git.is_ancestor(c, rc).unwrap() {
                    (Relation::Contains, None)
                } else {
                    continue;
                };
                refs.push(PinRef {
                    ref_name: r.name.clone(),
                    relation,
                    distance: distance.filter(|_| tag),
                });
            }
            refs.sort_by(|a, b| a.ref_name.cmp(&b.ref_name));
            PinRecord {
                state: [state::COMMIT_NOT_IN_MIRROR, state::IN_MIRROR][usize::from(there)],
                refs,
            }
        };
        let same = || {
            let of_all = target_pins(&entry, &pins).unwrap().records();
            let want: Vec<PinRecord> = pins.iter().map(|c| by_pair(c)).collect();
            assert_eq!(of_all, want);
            // The same when they are not read all at once: a commit that nothing
            // else leads to puts them over the bound.
            let mut more = entry.refs.clone();
            more.push(RefEntry {
                name: "refs/tags/zz".into(),
                commit: apart.clone(),
                root_tree: tree.clone(),
            });
            let in_parts = pins_in(&git, &more, &pins, 41);
            assert_eq!(in_parts.trouble(), None);
            assert_eq!(in_parts.records(), want);
            // A pin by itself, and against few refs.
            for (n, c) in pins.iter().enumerate().step_by(7) {
                assert_eq!(target_pins(&entry, &[*c]).unwrap().records(), want[n..=n]);
                let pin = [*c];
                let few = pins_in(&git, &entry.refs[..5], &pin, MAX_HISTORY);
                let names: Vec<&str> = entry.refs[..5].iter().map(|r| r.name.as_str()).collect();
                let mut of_few = want[n].clone();
                of_few.refs.retain(|r| names.contains(&r.ref_name.as_str()));
                assert_eq!((few.records(), few.trouble()), (vec![of_few], None));
            }
            of_all
        };
        let whole = same();
        for want in [Relation::PointsAt, Relation::Merged, Relation::Contains] {
            let n = whole.iter().flat_map(|r| &r.refs);
            assert!(n.filter(|r| r.relation == want).count() > 10, "{want:?}");
        }
        // A pin that was read, and refs that were not: what they are to it is told,
        // and no distance.
        let pin = [all[39].as_str()];
        let mut of_one = target_pins(&entry, &pin).unwrap();
        let whole_refs = of_one.record(0).refs;
        let tips: Vec<&str> = of_one.at.keys().copied().collect();
        of_one.ways.of_refs = git.ways_between(&tips, &pin, 0).of_refs;
        let refs = of_one.record(0).refs;
        let merged = |refs: &[PinRef]| -> Vec<(String, Option<u64>)> {
            let merged = refs.iter().filter(|r| r.relation == Relation::Merged);
            merged.map(|r| (r.ref_name.clone(), r.distance)).collect()
        };
        let (known, open) = (merged(&whole_refs), merged(&refs));
        assert!(known.iter().filter(|(_, d)| d.is_some()).count() > 5);
        assert!(open.iter().all(|(_, d)| d.is_none()), "{open:?}");
        let names = |of: Vec<(String, Option<u64>)>| of.into_iter().map(|(n, _)| n);
        assert!(names(known).eq(names(open)));

        let replace = format!("refs/replace/{}", all[20]);
        run(&["update-ref", &replace, &all[1]]);
        assert_eq!(same(), whole);
        std::fs::write(dir.join("shallow"), format!("{}\n", all[20])).unwrap();
        assert_ne!(same(), whole);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Git is stopped at its limit when it reads one commit. Only what leads to
    /// this commit is told to be unread, and all else is as without it, with few
    /// refs and with many, for a tag and for a branch.
    #[cfg(unix)]
    #[test]
    fn a_ref_at_which_git_is_stopped_changes_no_other() {
        use lanternfish_core::git::child::{ChildLimits, LimitKind};
        use lanternfish_core::git::hardened_git;
        let dir = std::env::temp_dir().join(format!("lf-pins-stuck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut init = hardened_git();
        init.args(["init", "-q", "--bare"]).arg(&dir);
        assert!(init.status().unwrap().success());
        let time = std::time::Duration::from_secs(3);
        let git = GitRepo::open(&dir).unwrap();
        let git = git.with_limits(ChildLimits {
            time,
            ..ChildLimits::INDEX
        });
        let run = |args: &[&str]| {
            let mut cmd = git.command();
            for who in ["AUTHOR", "COMMITTER"] {
                cmd.env(format!("GIT_{who}_NAME"), "t")
                    .env(format!("GIT_{who}_EMAIL"), "t@example.test")
                    .env(format!("GIT_{who}_DATE"), "@1000 +0000");
            }
            let out = cmd.args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let tree = run(&["mktree"]);
        let mut all: Vec<String> = Vec::new();
        for n in 0..30 {
            let text = format!("c{n}");
            let mut args = vec!["commit-tree", &tree, "-m", &text];
            if let Some(p) = all.last() {
                args.extend(["-p", p.as_str()]);
            }
            let id = run(&args);
            all.push(id);
        }
        let stuck = run(&["commit-tree", &tree, "-m", "stuck", "-p", &all[9]]);
        let above = run(&["commit-tree", &tree, "-m", "above", "-p", &stuck]);
        // Its file is a pipe that nobody writes to, so that git waits.
        let (at, file) = stuck.split_at(2);
        let file = dir.join("objects").join(at).join(file);
        std::fs::remove_file(&file).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&file).status();
        assert!(made.unwrap().success());
        let e = git.is_commit(&stuck).unwrap_err();
        let limit = lanternfish_core::Error::GitLimit {
            git_dir: Some(dir.clone()),
            kind: LimitKind::Time,
        };
        assert_eq!(e.to_string(), limit.to_string());

        let of = |name: &str, commit: &str| RefEntry {
            name: name.into(),
            commit: commit.into(),
            root_tree: tree.clone(),
        };
        let absent = "ab".repeat(20);
        let pins = [all[5].as_str(), &all[20], &absent];
        for (count, bad, commit) in [
            (2, "refs/heads/bad", &stuck),
            (2, "refs/tags/bad", &above),
            (30, "refs/heads/bad", &above),
        ] {
            let refs: Vec<RefEntry> = (30 - count..30)
                .map(|n| of(&format!("refs/tags/v{n}"), &all[n]))
                .collect();
            let without = pins_in(&git, &refs, &pins, MAX_HISTORY);
            assert_eq!(without.trouble(), None);
            let mut more = refs.clone();
            more.push(of(bad, commit));
            let with = pins_in(&git, &more, &pins, MAX_HISTORY);
            assert!(with.trouble().unwrap().contains(bad));
            for (mut with, without) in with.records().into_iter().zip(without.records()) {
                let own = with.refs.iter().filter(|r| r.ref_name == bad);
                let own: Vec<Relation> = own.map(|r| r.relation).collect();
                assert_eq!(own, [Relation::Unread], "{count}");
                with.refs.retain(|r| r.ref_name != bad);
                assert_eq!(with, without, "{count}");
            }
        }
        // A pin at which git is stopped is told to be unread, not to be absent.
        let refs = [of("refs/tags/v29", &all[29])];
        for (pin, want) in [(&stuck, state::COMMIT_UNREAD), (&above, state::IN_MIRROR)] {
            let pin = [pin.as_str()];
            let of_pin = pins_in(&git, &refs, &pin, MAX_HISTORY).record(0);
            assert_eq!(of_pin.state, want);
            assert_eq!(of_pin.refs.len(), 1);
            assert_eq!(of_pin.refs[0].relation, Relation::PinUnread);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

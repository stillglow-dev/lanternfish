//! Gerrit ref-level ACL → units (design §19.5). Pure: no network, no git.
//!
//! The adapter never evaluates Gerrit's rules itself. It splits a
//! project's refs into **classes** that Gerrit must answer identically, and
//! asks Gerrit (`check.access`) once per (principal, class). That is only
//! correct if two refs in one class really get the same answer, so:
//!
//! - **Signature.** A ref's signature is the sorted set of (chain member,
//!   section pattern) pairs, over every access section in the chain that
//!   holds a `read` or `owner` permission and whose pattern matches the
//!   ref. Gerrit evaluates a ref only through the sections that match it
//!   [GR4]. With exact names and `…/*` prefixes only, the matching patterns
//!   of one ref form a prefix chain, so their specificity order (most
//!   specific first) and the project order are the same for every ref with
//!   that signature. Equal signatures therefore get equal answers, whatever
//!   the rules say (DENY, BLOCK, exclusive, force).
//! - **Prefix patterns.** `refs/heads/release/*` matches every ref that
//!   starts with `refs/heads/release/`, at any depth (Gerrit access-control
//!   docs). Matching only one segment would drop the BLOCK pair from a
//!   deeper ref's signature and group it with an allowed class: a leak.
//! - **Over-split when unsure.** A regex (`^…`), a parameter (`${username}`,
//!   `${shardeduserid}`) or any other `*` anywhere in the chain gives every
//!   ref a singleton class. Probes make singletons correct by construction.
//! - **Repo mode.** If every relevant section in the chain is `refs/*`,
//!   every ref has the same signature, Gerrit's "can read all refs" path
//!   applies, and the project has one `Repo` unit.
//! - **Tags** (§19.5) follow reachability: a tag's class is derived from
//!   the set of branch classes whose indexed tip contains it, and a reader
//!   must hold one of them. If a narrower rule than `refs/*` matches the
//!   tag, the reader must also be allowed on the tag's own signature class
//!   (intersection, until R§5 Q5 is answered). A tag contained by no
//!   indexed branch is visible to nobody (under-grant, leak-safe).
//!
//! Class ids hash the signature, never the revision, so an unrelated
//! config edit does not re-key the index; probe answers are keyed by the
//! chain revisions instead.

use std::collections::{BTreeMap, BTreeSet};

use crate::model::{AclMode, Oid, RefTip};

use super::wire::WAccess;

/// The chain root.
pub const ALL_PROJECTS: &str = "All-Projects";
/// The accounts and groups project (never indexed).
pub const ALL_USERS: &str = "All-Users";

/// Permissions whose sections can change what a principal may read.
const READ_PERMS: [&str; 2] = ["read", "owner"];

/// Group UUID Gerrit uses for anonymous users.
const ANONYMOUS_GROUP: &str = "global:Anonymous-Users";

/// The probe key of a project in repo mode.
pub const REPO_PROBE: &str = "repo";

/// A rule action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    Allow,
    Deny,
    Block,
}

impl Action {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "ALLOW" => Some(Self::Allow),
            "DENY" => Some(Self::Deny),
            "BLOCK" => Some(Self::Block),
            _ => None,
        }
    }
}

/// One `read` rule (kept for disclosure and tests; classes use sections).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReadRule {
    pub member: String,
    pub pattern: String,
    pub group: String,
    pub action: Action,
    pub exclusive: bool,
}

/// One project of the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub project: String,
    pub revision: Option<String>,
    /// Patterns of sections holding a `read` or `owner` permission.
    pub sections: BTreeSet<String>,
    pub rules: Vec<ReadRule>,
}

/// `[p, parent, …, All-Projects]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    pub members: Vec<Member>,
}

/// A ref pattern, as far as this module understands it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pat<'a> {
    Exact(&'a str),
    /// `X/*` as the prefix `X/`.
    Prefix(&'a str),
    /// Regex, parameterised, or a `*` anywhere else.
    Opaque,
}

fn pat(p: &str) -> Pat<'_> {
    if p.starts_with('^') || p.contains("${") {
        return Pat::Opaque;
    }
    if let Some(prefix) = p.strip_suffix('*')
        && prefix.ends_with('/')
        && !prefix.contains('*')
    {
        return Pat::Prefix(prefix);
    }
    if p.contains('*') {
        Pat::Opaque
    } else {
        Pat::Exact(p)
    }
}

/// The namespaces the indexer keeps (design §10.3, step 1).
const INDEXED_NS: [&str; 2] = ["refs/heads/", "refs/tags/"];

/// Whether a section pattern could match a ref in an indexed namespace or
/// one of `refs`. Opaque patterns always could.
fn can_reach_indexed(p: &str, refs: &[RefTip]) -> bool {
    let q = pat(p);
    let ns = match q {
        Pat::Opaque => true,
        Pat::Exact(e) => INDEXED_NS.iter().any(|n| e.starts_with(n)),
        Pat::Prefix(x) => INDEXED_NS
            .iter()
            .any(|n| n.starts_with(x) || x.starts_with(n)),
    };
    ns || refs.iter().any(|t| matches(&q, &t.name))
}

/// Whether a non-opaque pattern matches a ref (`Opaque` never "matches";
/// callers switch to singletons before asking).
fn matches(p: &Pat<'_>, r: &str) -> bool {
    match p {
        Pat::Exact(e) => r == *e,
        Pat::Prefix(x) => r.len() > x.len() && r.starts_with(x),
        Pat::Opaque => false,
    }
}

impl Chain {
    /// Build the chain from `/access` answers in order (project first).
    /// Each member must name the next as its parent, the last must be
    /// All-Projects with no parent, and no project may repeat.
    pub fn from_access(list: &[(String, WAccess)]) -> Result<Self, String> {
        if list.is_empty() {
            return Err("empty access chain".into());
        }
        let mut seen = BTreeSet::new();
        let mut members = Vec::with_capacity(list.len());
        for (i, (project, a)) in list.iter().enumerate() {
            if !seen.insert(project.as_str()) {
                return Err(format!("access chain repeats {project}"));
            }
            let parent = a
                .inherits_from
                .as_ref()
                .and_then(|p| p.name.clone().or_else(|| p.id.clone()));
            match (list.get(i + 1), parent) {
                (Some((next, _)), Some(p)) if &p == next => {}
                (None, None) if project == ALL_PROJECTS => {}
                (None, Some(p)) => {
                    return Err(format!("access chain stops at {project} (parent {p})"));
                }
                (None, None) => return Err(format!("{project} has no parent")),
                (Some((next, _)), p) => {
                    return Err(format!("{project}: parent {p:?}, expected {next}"));
                }
            }
            let mut sections = BTreeSet::new();
            let mut rules = Vec::new();
            for (pattern, sec) in &a.local {
                if pattern.is_empty() || pattern.chars().any(char::is_control) {
                    return Err(format!("{project}: invalid section pattern"));
                }
                for perm in READ_PERMS {
                    let Some(p) = sec.permissions.get(perm) else {
                        continue;
                    };
                    sections.insert(pattern.clone());
                    for (group, r) in &p.rules {
                        let action = Action::parse(&r.action).ok_or_else(|| {
                            format!("{project}: unknown {perm} action {:?}", r.action)
                        })?;
                        if perm == "read" {
                            rules.push(ReadRule {
                                member: project.clone(),
                                pattern: pattern.clone(),
                                group: group.clone(),
                                action,
                                exclusive: p.exclusive.unwrap_or(false),
                            });
                        }
                    }
                }
            }
            members.push(Member {
                project: project.clone(),
                revision: a.revision.clone(),
                sections,
                rules,
            });
        }
        Ok(Self { members })
    }

    /// The probe-cache and verification key: every member's config
    /// revision. `None` when any member has none (review M3): a key with a
    /// placeholder would be constant across config changes, so nothing
    /// could be verified or kept against it.
    pub fn revisions_key(&self) -> Option<String> {
        revisions_key(
            self.members
                .iter()
                .map(|m| (m.project.as_str(), m.revision.as_deref())),
        )
    }

    fn pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.members.iter().flat_map(|m| {
            m.sections
                .iter()
                .map(move |s| (m.project.as_str(), s.as_str()))
        })
    }

    /// Any pattern this module cannot match exactly.
    pub fn has_opaque(&self) -> bool {
        self.pairs().any(|(_, p)| pat(p) == Pat::Opaque)
    }

    /// Every section that can reach an indexed ref is `refs/*`.
    ///
    /// A section that can match no ref in the indexed namespaces
    /// (`refs/heads/`, `refs/tags/`) and none of `refs` (Gerrit's default
    /// `refs/meta/config` exclusive read, `refs/for/*`, …) cannot change any
    /// indexed ref's answer, so it does not force class mode. The check is
    /// by namespace, not by the refs that exist now: a `refs/heads/x/*`
    /// rule keeps the project in class mode even before `x/` exists, so a
    /// branch created later is never covered by a repo-wide unit it should
    /// not be.
    pub fn all_refs_star(&self, refs: &[RefTip]) -> bool {
        self.pairs()
            .filter(|(_, p)| can_reach_indexed(p, refs))
            .all(|(_, p)| p == "refs/*")
    }

    /// An ALLOW read rule for anonymous users: such readers cannot be
    /// probed (`check.access` needs an account), so the snapshot discloses
    /// that they are not granted.
    pub fn anonymous_read(&self) -> bool {
        self.members.iter().any(|m| {
            m.rules
                .iter()
                .any(|r| r.group == ANONYMOUS_GROUP && r.action == Action::Allow)
        })
    }

    /// Every relevant section pattern (for `Granularity::RepoRef`).
    pub fn patterns(&self) -> Vec<String> {
        let set: BTreeSet<String> = self.pairs().map(|(_, p)| p.to_string()).collect();
        set.into_iter().collect()
    }

    /// The signature of a ref (requires `!has_opaque()`).
    pub fn signature(&self, r: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .pairs()
            .filter(|(_, p)| matches(&pat(p), r))
            .map(|(m, p)| (m.to_string(), p.to_string()))
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

fn hash_hex(domain: &[u8], parts: &[&str]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(domain);
    for p in parts {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    let b = h.finalize();
    b.as_bytes()[..16]
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// The class id of a signature.
pub fn signature_class(sig: &[(String, String)]) -> String {
    let flat: Vec<&str> = sig
        .iter()
        .flat_map(|(m, p)| [m.as_str(), p.as_str()])
        .collect();
    format!(
        "b:{}",
        hash_hex(b"lanternfish-scm/gerrit-class/sig/v1\0", &flat)
    )
}

fn singleton_class(r: &str) -> String {
    format!(
        "s:{}",
        hash_hex(b"lanternfish-scm/gerrit-class/single/v1\0", &[r])
    )
}

#[cfg(test)]
thread_local! {
    static TAG_CLASS_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn tag_class(any_of: &BTreeSet<String>, also: Option<&str>) -> String {
    #[cfg(test)]
    TAG_CLASS_HASHES.with(|n| n.set(n.get() + 1));
    let mut parts: Vec<&str> = any_of.iter().map(String::as_str).collect();
    parts.push("|");
    if let Some(a) = also {
        parts.push(a);
    }
    format!(
        "{}{}",
        crate::store::REF_CLASS_TAG_PREFIX,
        hash_hex(b"lanternfish-scm/gerrit-class/tag/v1\0", &parts)
    )
}

/// What a reader of a tag class must hold.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TagClass {
    /// At least one of these branch classes.
    pub any_of: BTreeSet<String>,
    /// And this class, when a rule narrower than `refs/*` matches the tag.
    pub also: Option<String>,
}

/// A project's derived ACL structure.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Structure {
    pub mode: AclMode,
    pub input_digest: String,
    /// ref → class (classes mode only).
    pub assign: BTreeMap<String, String>,
    /// Probe class → representative ref. In repo mode the single key is
    /// [`REPO_PROBE`] (absent when the project has no indexed refs).
    pub probes: BTreeMap<String, String>,
    pub tags: BTreeMap<String, TagClass>,
    /// Probe answers are valid only for this chain revision set.
    pub chain_key: String,
    pub patterns: Vec<String>,
    pub anonymous_read: bool,
    /// The chain's parent links, `child → parent`.
    pub parents: Vec<(String, String)>,
    /// The chain members, `[p, parent, …, All-Projects]`.
    pub members: Vec<String>,
    /// Revisions in the same order as members, for checking a single /access observation.
    pub member_revisions: Vec<String>,
    /// The indexed tips the structure was derived from (`refs/meta/*`
    /// excluded). A tag class depends on these: see [`Structure::withheld`].
    /// Not saved (review L2): a reused structure restores them from the
    /// indexed inputs only after a full digest match.
    #[serde(skip)]
    pub tips: BTreeMap<String, RefTip>,
    /// Carried only from a successful derivation to its store transaction.
    #[serde(skip)]
    pub(super) pending_record: Option<std::sync::Arc<crate::store::StructureRecord>>,
}

impl Structure {
    /// Only accept a saved layout whose dependency index can be reconstructed
    /// unambiguously. The parent links must match the ordered member chain.
    pub fn valid_for_repo(&self, repo: &str) -> bool {
        self.members.first().map(String::as_str) == Some(repo)
            && self.members.last().map(String::as_str) == Some(ALL_PROJECTS)
            && self.members.len() == self.member_revisions.len()
            && self.members.iter().all(|p| super::wire::valid_project(p))
            && self.members.iter().collect::<BTreeSet<_>>().len() == self.members.len()
            && self.member_revisions.iter().all(|r| !r.is_empty())
            && self
                .parents
                .iter()
                .map(|(c, p)| (c, p))
                .eq(self.members.iter().zip(self.members.iter().skip(1)))
            && revisions_key(
                self.members
                    .iter()
                    .zip(&self.member_revisions)
                    .map(|(p, r)| (p.as_str(), Some(r.as_str()))),
            )
            .as_ref()
                == Some(&self.chain_key)
    }

    /// The tips each assignment depends on (design §19.5, M9). A branch
    /// class is a function of the ref name and the chain only, so it
    /// requires nothing. A tag's class was derived from the tag's own tip
    /// and from which branches contain it, so it requires the tag's tip and
    /// the tip of every branch whose class is in its `any_of`: if any of
    /// them moved since the derivation, the tag may no longer be reachable
    /// from those classes and the assignment must not be written. A branch
    /// outside `any_of` that moved can only add containing classes, so the
    /// stale assignment under-grants at worst.
    pub fn withheld(&self, stored: &BTreeMap<String, String>) -> Vec<String> {
        let fresh = |name: &str| {
            self.tips
                .get(name)
                .is_some_and(|t| stored.get(name).map(String::as_str) == Some(t.oid.as_str()))
        };
        let moved: BTreeSet<_> = self
            .assign
            .iter()
            .filter(|(name, _)| !is_tag(name) && !fresh(name))
            .map(|(_, class)| class.clone())
            .collect();
        let stale_classes: BTreeSet<_> = self
            .tags
            .iter()
            .filter(|(_, tag)| !tag.any_of.is_disjoint(&moved))
            .map(|(class, _)| class)
            .collect();
        self.assign
            .iter()
            .filter(|(name, class)| is_tag(name) && (!fresh(name) || stale_classes.contains(class)))
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// Why a structure could not be derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeriveError {
    /// More probe classes than `max_probe_refs`: the project is held.
    /// Counted before any reachability work (review M5), so a branch
    /// creator cannot make every attempt cost tags × branches.
    TooManyClasses {
        classes: usize,
        cap: usize,
    },
    /// A chain member has no config revision (review M3): the structure
    /// could never be verified against a fresh read.
    NoRevision {
        project: String,
    },
    /// The reachability oracle failed.
    Reach(String),
    Held(super::StructureHold),
}

fn is_tag(r: &str) -> bool {
    r.starts_with("refs/tags/")
}

fn repo_rep(refs: &[RefTip]) -> Option<String> {
    for want in ["refs/heads/main", "refs/heads/master"] {
        if refs.iter().any(|t| t.name == want) {
            return Some(want.to_string());
        }
    }
    refs.iter()
        .find(|t| t.name.starts_with("refs/heads/"))
        .or_else(|| refs.first())
        .map(|t| t.name.clone())
}

/// `project@revision,…` over a chain's members, or `None` when any member
/// has no revision (review M3).
pub fn revisions_key<'a>(
    members: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Option<String> {
    let mut parts = Vec::new();
    for (p, r) in members {
        parts.push(format!("{p}@{}", r.filter(|rev| !rev.is_empty())?));
    }
    Some(parts.join(","))
}

/// Hash fixed-width integers and length-prefixed strings. Member names and
/// revisions are separate fields, including when a name contains punctuation.
pub(super) fn input_digest(chain: &Chain, refs: &[RefTip], max_probe_refs: usize) -> String {
    let mut h = blake3::Hasher::new_derive_key("lanternfish Gerrit structure derivation");
    h.update(&super::STRUCTURE_VERSION.to_le_bytes());
    h.update(&(max_probe_refs as u64).to_le_bytes());
    h.update(&(chain.members.len() as u64).to_le_bytes());
    let mut field = |s: &str| {
        h.update(&(s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    for member in &chain.members {
        field(&member.project);
        field(member.revision.as_deref().unwrap_or_default());
    }
    let mut sorted: Vec<_> = refs.iter().collect();
    sorted.sort_unstable();
    for tip in sorted {
        field(&tip.name);
        field(tip.oid.as_str());
        field(tip.peeled.as_ref().map_or("", Oid::as_str));
    }
    h.finalize().to_hex().to_string()
}

/// Immutable branch heads grouped by permission class.
pub type BranchGroups = BTreeMap<String, BTreeSet<Oid>>;
/// Indexed tag commit to all branch classes containing it.
pub type Reached = BTreeMap<Oid, BTreeSet<String>>;

/// In-memory ref classification has a separate deterministic ceiling.
pub(super) struct ClassWork {
    pub start: std::time::Instant,
    used: u64,
    limit: u64,
    walks: u64,
}

impl ClassWork {
    pub fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            used: 0,
            limit: 8_000_000,
            walks: 0,
        }
    }

    pub(super) fn output_overflow(&self, bytes: u64) -> DeriveError {
        DeriveError::Held(super::StructureHold::ReachBudget {
            walks: self.walks,
            work: bytes,
        })
    }

    pub(super) fn charge(&mut self, units: u64) -> Result<(), DeriveError> {
        self.used = self.used.saturating_add(units);
        if self.used > self.limit {
            return Err(DeriveError::Held(super::StructureHold::ReachBudget {
                walks: self.walks,
                work: self.used,
            }));
        }
        if self.start.elapsed() >= super::reach::TIMEOUT {
            return Err(DeriveError::Held(super::StructureHold::ReachTimeout {
                walks: self.walks,
                work: self.used,
                elapsed_ms: self.start.elapsed().as_millis() as u64,
            }));
        }
        Ok(())
    }

    pub fn digest(
        &mut self,
        chain: &Chain,
        refs: &[RefTip],
        cap: usize,
    ) -> Result<String, DeriveError> {
        // Reserve the ordered-input hash work before sorting. Ref names are
        // length-capped by RefTip, and common prefixes cost comparisons too.
        let depth = (refs.len().max(1).ilog2() + 1) as u64;
        for t in refs {
            self.charge(depth * (1 + t.name.len() as u64 / 64))?;
        }
        let digest = input_digest(chain, refs, cap);
        self.charge(0)?;
        Ok(digest)
    }
}

#[cfg(test)]
pub(super) fn derive_grouped(
    chain: &Chain,
    refs: &[RefTip],
    cap: usize,
    reach: impl FnOnce(&BranchGroups, &[&RefTip]) -> Result<Reached, DeriveError>,
) -> Result<Structure, DeriveError> {
    let mut work = ClassWork::new();
    let digest = work.digest(chain, refs, cap)?;
    derive_bounded(chain, refs, cap, digest, &mut work, reach)
}

#[cfg(test)]
fn derive(
    chain: &Chain,
    refs: &[RefTip],
    contains: &mut dyn FnMut(&Oid, &Oid) -> Result<bool, String>,
    max_probe_refs: usize,
) -> Result<Structure, DeriveError> {
    derive_grouped(chain, refs, max_probe_refs, |groups, tags| {
        let mut reached = Reached::new();
        for (class, heads) in groups {
            for tag in tags {
                for head in heads {
                    if contains(tag.commit(), head).map_err(DeriveError::Reach)? {
                        reached
                            .entry(tag.commit().clone())
                            .or_default()
                            .insert(class.clone());
                        break;
                    }
                }
            }
        }
        Ok(reached)
    })
}

pub(super) fn derive_bounded(
    chain: &Chain,
    refs: &[RefTip],
    max_probe_refs: usize,
    digest: String,
    work: &mut ClassWork,
    reach: impl FnOnce(&BranchGroups, &[&RefTip]) -> Result<Reached, DeriveError>,
) -> Result<Structure, DeriveError> {
    let Some(chain_key) = chain.revisions_key() else {
        let project = chain
            .members
            .iter()
            .find(|m| m.revision.as_deref().is_none_or(str::is_empty))
            .map(|m| m.project.clone())
            .unwrap_or_default();
        return Err(DeriveError::NoRevision { project });
    };
    let parents = chain
        .members
        .windows(2)
        .map(|w| (w[0].project.clone(), w[1].project.clone()))
        .collect();
    let base = |mode| Structure {
        mode,
        input_digest: digest,
        assign: BTreeMap::new(),
        probes: BTreeMap::new(),
        tags: BTreeMap::new(),
        chain_key: chain_key.clone(),
        patterns: chain.patterns(),
        anonymous_read: chain.anonymous_read(),
        parents,
        members: chain.members.iter().map(|m| m.project.clone()).collect(),
        member_revisions: chain
            .members
            .iter()
            .map(|m| m.revision.clone().expect("checked chain revision"))
            .collect(),
        tips: refs.iter().map(|t| (t.name.clone(), t.clone())).collect(),
        pending_record: None,
    };
    // Checking whether non-indexed namespaces matter can otherwise scan all
    // refs once per rule. Only those rules require an actual-name lookup.
    let names: BTreeSet<_> = refs.iter().map(|r| r.name.as_str()).collect();
    let mut repo_mode = true;
    let mut opaque = false;
    let mut signature_units = 1;
    for (member, pattern) in chain.pairs() {
        let units = 1 + (member.len() + pattern.len()) as u64 / 64;
        work.charge(units)?;
        signature_units += units;
        let kind = pat(pattern);
        opaque |= kind == Pat::Opaque;
        if pattern != "refs/*"
            && (can_reach_indexed(pattern, &[])
                || match kind {
                    Pat::Exact(name) => names.contains(name),
                    Pat::Prefix(prefix) => names
                        .range(prefix..)
                        .next()
                        .is_some_and(|n| matches(&kind, n)),
                    Pat::Opaque => true,
                })
        {
            repo_mode = false;
        }
    }
    if repo_mode {
        let mut s = base(AclMode::Repo);
        if let Some(rep) = repo_rep(refs) {
            s.probes.insert(REPO_PROBE.to_string(), rep);
        }
        work.charge(0)?;
        return Ok(s);
    }
    let mut s = base(AclMode::Classes);
    let mut groups = BranchGroups::new();
    let mut tags = Vec::new();
    for tip in refs {
        work.charge(if opaque { 1 } else { signature_units })?;
        let tag = is_tag(&tip.name);
        let class = if opaque {
            Some(singleton_class(&tip.name))
        } else {
            let sig = chain.signature(&tip.name);
            (!tag || sig.iter().any(|(_, p)| p != "refs/*")).then(|| signature_class(&sig))
        };
        if let Some(c) = &class {
            s.probes
                .entry(c.clone())
                .or_insert_with(|| tip.name.clone());
            if s.probes.len() > max_probe_refs {
                return Err(DeriveError::TooManyClasses {
                    classes: s.probes.len(),
                    cap: max_probe_refs,
                });
            }
        }
        if tag {
            tags.push((tip, class));
        } else {
            let c = class.expect("every branch has a probe class");
            groups
                .entry(c.clone())
                .or_default()
                .insert(tip.commit().clone());
            s.assign.insert(tip.name.clone(), c);
        }
    }
    let targets: Vec<_> = tags.iter().map(|(t, _)| *t).collect();
    let reached = if !tags.is_empty() && !groups.is_empty() {
        work.walks = super::reach::planned_walks(&groups);
        reach(&groups, &targets)?
    } else {
        Reached::new()
    };
    work.charge(0)?;
    // Index 0 is the empty reach set. Compare a set only once per distinct
    // reached commit; repeated names never copy/hash/compare the set.
    let empty = BTreeSet::new();
    let mut sets = vec![&empty];
    let mut interned = BTreeMap::from([(&empty, 0usize)]);
    let mut by_commit = BTreeMap::new();
    for (commit, classes) in &reached {
        let depth = (interned.len().ilog2() + 2) as u64;
        work.charge((1 + classes.len() as u64) * depth)?;
        let set = *interned.entry(classes).or_insert_with(|| {
            sets.push(classes);
            sets.len() - 1
        });
        by_commit.insert(commit, set);
    }
    let mut finalized = BTreeMap::new();
    for (tip, own) in tags {
        work.charge(1)?;
        let set = by_commit.get(tip.commit()).copied().unwrap_or(0);
        let key = (set, own);
        let id = match finalized.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let classes = sets[set];
                work.charge(1 + classes.len() as u64)?;
                let own = &entry.key().1;
                let id = tag_class(classes, own.as_deref());
                s.tags.insert(
                    id.clone(),
                    TagClass {
                        any_of: classes.clone(),
                        also: own.clone(),
                    },
                );
                entry.insert(id)
            }
        };
        s.assign.insert(tip.name.clone(), id.clone());
    }
    work.charge(0)?;
    Ok(s)
}

/// The classes a principal holds, from its probe answers (`allowed` holds
/// the probe keys Gerrit allowed). Tag classes need one branch class of
/// their set (and their own class when narrowed).
pub fn granted_classes(s: &Structure, allowed: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = allowed
        .iter()
        .filter(|c| s.probes.contains_key(*c))
        .cloned()
        .collect();
    for (id, t) in &s.tags {
        let reach = t.any_of.iter().any(|c| allowed.contains(c));
        let own = t.also.as_ref().is_none_or(|a| allowed.contains(a));
        if reach && own {
            out.insert(id.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosts::gerrit::wire::{WPermission, WProjectRef, WRule, WSection};

    fn oid(c: char) -> Oid {
        Oid::new(std::iter::repeat_n(c, 40).collect::<String>()).unwrap()
    }
    fn tip(n: &str, c: char) -> RefTip {
        RefTip::new(n, oid(c), None).unwrap()
    }
    fn access(parent: Option<&str>, rev: &str, rules: &[(&str, &str, &str, bool)]) -> WAccess {
        let mut local: BTreeMap<String, WSection> = BTreeMap::new();
        for (pattern, group, action, exclusive) in rules {
            let sec = local.entry(pattern.to_string()).or_insert(WSection {
                permissions: BTreeMap::new(),
            });
            let p = sec.permissions.entry("read".into()).or_insert(WPermission {
                exclusive: None,
                rules: BTreeMap::new(),
            });
            if *exclusive {
                p.exclusive = Some(true);
            }
            p.rules.insert(
                group.to_string(),
                WRule {
                    action: action.to_string(),
                    force: None,
                },
            );
        }
        WAccess {
            revision: Some(rev.into()),
            inherits_from: parent.map(|p| WProjectRef {
                id: Some(p.into()),
                name: Some(p.into()),
            }),
            local,
        }
    }
    fn root() -> (String, WAccess) {
        (
            ALL_PROJECTS.into(),
            access(
                None,
                "r0",
                &[("refs/*", "global:Registered-Users", "ALLOW", false)],
            ),
        )
    }
    fn no_reach(_: &Oid, _: &Oid) -> Result<bool, String> {
        Ok(false)
    }

    #[test]
    fn chain_links_are_checked() {
        let p = ("p".to_string(), access(Some(ALL_PROJECTS), "r1", &[]));
        assert!(Chain::from_access(&[p.clone(), root()]).is_ok());
        assert!(
            Chain::from_access(std::slice::from_ref(&p)).is_err(),
            "must end at All-Projects"
        );
        let wrong = ("p".to_string(), access(Some("q"), "r1", &[]));
        assert!(Chain::from_access(&[wrong, root()]).is_err());
        assert!(Chain::from_access(&[root(), root()]).is_err());
        let bad = (
            "p".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[("refs/*", "g", "INTERACTIVE", false)],
            ),
        );
        assert!(Chain::from_access(&[bad, root()]).is_err());
    }

    /// Gerrit's default All-Projects keeps an exclusive read on
    /// `refs/meta/config` (owners only). It can never match an indexed ref,
    /// so it must not force class mode; a branch-namespace rule must, even
    /// before any ref under it exists.
    #[test]
    fn unreachable_sections_do_not_force_classes() {
        let all = (
            ALL_PROJECTS.to_string(),
            access(
                None,
                "r0",
                &[
                    ("refs/*", "global:Registered-Users", "ALLOW", false),
                    ("refs/meta/config", "global:Project-Owners", "ALLOW", true),
                    ("refs/for/*", "global:Registered-Users", "ALLOW", false),
                ],
            ),
        );
        let p = ("p".to_string(), access(Some(ALL_PROJECTS), "r1", &[]));
        let c = Chain::from_access(&[p, all.clone()]).unwrap();
        let refs = [tip("refs/heads/main", 'a'), tip("refs/tags/v1", 'a')];
        assert_eq!(
            derive(&c, &refs, &mut no_reach, 200).unwrap().mode,
            AclMode::Repo
        );
        // A rule under refs/heads/ forces classes before `x/` exists.
        let q = (
            "q".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[("refs/heads/x/*", "c", "BLOCK", false)],
            ),
        );
        let c = Chain::from_access(&[q, all.clone()]).unwrap();
        assert_eq!(
            derive(&c, &refs, &mut no_reach, 200).unwrap().mode,
            AclMode::Classes
        );
        // So does a rule matching an indexed ref outside heads and tags.
        let n = (
            "n".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[("refs/notes/*", "c", "DENY", false)],
            ),
        );
        let c = Chain::from_access(&[n, all]).unwrap();
        let odd = [tip("refs/heads/main", 'a'), tip("refs/notes/commits", 'b')];
        assert_eq!(
            derive(&c, &refs, &mut no_reach, 200).unwrap().mode,
            AclMode::Repo
        );
        assert_eq!(
            derive(&c, &odd, &mut no_reach, 200).unwrap().mode,
            AclMode::Classes
        );
    }

    /// Review L3: the saved form of a structure (`acl_structure`) is
    /// pinned. If this fails, the format changed: bump
    /// `STRUCTURE_VERSION` (so saved rows of the old form are dropped on
    /// load, never misread) and update both values here.
    #[test]
    fn the_saved_structure_format_is_pinned_to_its_version() {
        const GOLDEN: &str = r#"{"mode":"classes","input_digest":"7c32362e0ade1ce463d43bd2872f62c1a80f7711d1e9a4e65d41f38451217c91","assign":{"refs/heads/main":"s:c3277db1d0e224d95fd437ffdf09c9e5","refs/heads/secret":"s:967fd3b9ae6707415eea5a155b7f1bc6","refs/tags/v1":"t:aab842a54c8e33cf63789c1e4b9ef257","refs/tags/v2":"t:09173b9afb647e5ea9ddef1874c715e1"},"probes":{"s:1a1f93b5bb70c4c4a22929baf9948ae8":"refs/tags/v1","s:967fd3b9ae6707415eea5a155b7f1bc6":"refs/heads/secret","s:c3277db1d0e224d95fd437ffdf09c9e5":"refs/heads/main","s:d4cc5c46f1d136fd2bc990f238c1956d":"refs/tags/v2"},"tags":{"t:09173b9afb647e5ea9ddef1874c715e1":{"any_of":[],"also":"s:d4cc5c46f1d136fd2bc990f238c1956d"},"t:aab842a54c8e33cf63789c1e4b9ef257":{"any_of":["s:c3277db1d0e224d95fd437ffdf09c9e5"],"also":"s:1a1f93b5bb70c4c4a22929baf9948ae8"}},"chain_key":"monorepo@m1,All-Projects@r0","patterns":["refs/*","refs/heads/secret","refs/tags/v2*"],"anonymous_read":false,"parents":[["monorepo","All-Projects"]],"members":["monorepo","All-Projects"],"member_revisions":["m1","r0"]}"#;
        let mono = (
            "monorepo".to_string(),
            access(
                Some(ALL_PROJECTS),
                "m1",
                &[
                    ("refs/heads/secret", "contractors", "DENY", false),
                    ("refs/tags/v2*", "contractors", "ALLOW", false),
                ],
            ),
        );
        let c = Chain::from_access(&[mono, root()]).unwrap();
        let refs = [
            tip("refs/heads/main", 'a'),
            tip("refs/heads/secret", 'b'),
            tip("refs/tags/v1", 'a'),
            tip("refs/tags/v2", 'c'),
        ];
        let mut reach = |t: &Oid, b: &Oid| Ok(t == b);
        let s = derive(&c, &refs, &mut reach, 200).unwrap();
        use crate::hosts::gerrit::saved;
        use crate::model::{HostId, HostRepoId, RepoKey};
        let key = RepoKey::new(
            HostId::new("gerrit").unwrap(),
            HostRepoId::new("monorepo").unwrap(),
        );
        let record = saved::encode(&key, &s, saved::MAX_LAYOUT_BYTES).unwrap();
        const CHECKSUM: &str = "109c269483688c79be14a2b4c97ebb405ab1e4e5a6be3a91bb6d661062b01f22";
        let expected = format!(r#"{{"checksum":"{CHECKSUM}","layout":{GOLDEN}}}"#);
        assert_eq!(
            (record.version, record.json.as_str()),
            (4, expected.as_str()),
            "the saved structure format changed: bump STRUCTURE_VERSION"
        );
        let bound = record.json.len();
        assert!(saved::encode(&key, &s, bound - 1).is_err());
        assert_eq!(saved::encode(&key, &s, bound).unwrap().json, record.json);
        let other = RepoKey::new(HostId::new("other").unwrap(), key.repo.clone());
        assert_eq!(
            saved::decode(&other, record.json.as_bytes()).unwrap_err(),
            "checksum"
        );
        let back = saved::decode(&key, record.json.as_bytes()).unwrap();
        assert_eq!(back.assign, s.assign);
        assert!(back.tips.is_empty(), "tips are not saved (review L2)");
    }

    /// Review M3: a chain member with no config revision derives nothing
    /// (a placeholder would make the key constant across config edits).
    #[test]
    fn a_chain_member_without_a_revision_derives_nothing() {
        let p = ("p".to_string(), access(Some(ALL_PROJECTS), "r1", &[]));
        let mut c = Chain::from_access(&[p, root()]).unwrap();
        assert!(c.revisions_key().is_some());
        c.members[0].revision = None;
        assert_eq!(c.revisions_key(), None);
        let refs = [tip("refs/heads/main", 'a')];
        assert!(matches!(
            derive(&c, &refs, &mut no_reach, 200),
            Err(DeriveError::NoRevision { project }) if project == "p"
        ));
    }

    /// Review M5: the class cap is checked before any reachability is
    /// asked, so a project over the cap costs O(refs), never tags ×
    /// branches, on every attempt.
    #[test]
    fn the_class_cap_stops_before_any_reachability_work() {
        let p = (
            "p".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[("refs/heads/sandbox/${username}/*", "g", "ALLOW", false)],
            ),
        );
        let c = Chain::from_access(&[p, root()]).unwrap();
        assert!(c.has_opaque());
        let mut refs: Vec<RefTip> = (0..50)
            .map(|i| RefTip::new(format!("refs/heads/b{i:02}"), oid('a'), None).unwrap())
            .collect();
        refs.extend(
            (0..50).map(|i| RefTip::new(format!("refs/tags/t{i:02}"), oid('b'), None).unwrap()),
        );
        let mut asked = 0usize;
        let mut count = |_: &Oid, _: &Oid| {
            asked += 1;
            Ok(false)
        };
        assert!(matches!(
            derive(&c, &refs, &mut count, 60),
            Err(DeriveError::TooManyClasses {
                classes: 61,
                cap: 60
            })
        ));
        assert_eq!(asked, 0, "reachability was asked before the cap check");
        // Under the cap, the same refs derive (and ask).
        let mut asked = 0usize;
        let mut count = |_: &Oid, _: &Oid| {
            asked += 1;
            Ok(false)
        };
        assert!(derive(&c, &refs, &mut count, 200).is_ok());
        assert!(asked > 0);
    }

    #[test]
    fn only_refs_star_is_repo_mode() {
        let p = (
            "core-api".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[
                    ("refs/*", "global:Registered-Users", "DENY", false),
                    ("refs/*", "core", "ALLOW", false),
                ],
            ),
        );
        let c = Chain::from_access(&[p, root()]).unwrap();
        let refs = [tip("refs/heads/dev", 'a'), tip("refs/heads/main", 'b')];
        let s = derive(&c, &refs, &mut no_reach, 200).unwrap();
        assert_eq!(s.mode, AclMode::Repo);
        assert_eq!(s.probes[REPO_PROBE], "refs/heads/main");
        assert!(s.assign.is_empty());
    }

    /// The stand's monorepo + monorepo-child (DENY on secret, BLOCK on
    /// release/*, child ALLOW that must not beat the BLOCK): release refs
    /// at any depth share a class distinct from main and secret.
    #[test]
    fn deny_block_and_inherited_rules_split_classes() {
        let mono = (
            "monorepo".to_string(),
            access(
                Some(ALL_PROJECTS),
                "m1",
                &[
                    ("refs/heads/secret", "contractors", "DENY", false),
                    ("refs/heads/release/*", "contractors", "BLOCK", false),
                ],
            ),
        );
        let child = (
            "monorepo-child".to_string(),
            access(
                Some("monorepo"),
                "c1",
                &[("refs/heads/release/*", "contractors", "ALLOW", false)],
            ),
        );
        let c = Chain::from_access(&[child, mono, root()]).unwrap();
        let refs = [
            tip("refs/heads/main", 'a'),
            tip("refs/heads/secret", 'b'),
            tip("refs/heads/release/1.0", 'c'),
            tip("refs/heads/release/1.0/hotfix", 'd'),
            tip("refs/heads/releases", 'e'),
        ];
        let s = derive(&c, &refs, &mut no_reach, 200).unwrap();
        assert_eq!(s.mode, AclMode::Classes);
        let cl = |r: &str| s.assign[r].clone();
        assert_eq!(
            cl("refs/heads/release/1.0"),
            cl("refs/heads/release/1.0/hotfix")
        );
        assert_ne!(cl("refs/heads/release/1.0"), cl("refs/heads/main"));
        assert_ne!(cl("refs/heads/secret"), cl("refs/heads/main"));
        // `releases` is not under `release/`.
        assert_eq!(cl("refs/heads/releases"), cl("refs/heads/main"));
        assert_eq!(s.probes.len(), 3);
        // The deep ref's signature carries the parent's BLOCK section.
        let sig = c.signature("refs/heads/release/1.0/hotfix");
        assert!(sig.contains(&("monorepo".into(), "refs/heads/release/*".into())));
        assert!(sig.contains(&("monorepo-child".into(), "refs/heads/release/*".into())));
        // Class ids ignore revisions; the probe key does not.
        let mut c2 = c.clone();
        c2.members[1].revision = Some("m2".into());
        let s2 = derive(&c2, &refs, &mut no_reach, 200).unwrap();
        assert_eq!(s.assign, s2.assign);
        assert_ne!(s.chain_key, s2.chain_key);
    }

    #[test]
    fn exclusive_sections_split_like_any_other() {
        let p = (
            "p".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[("refs/heads/private/*", "only-dave", "ALLOW", true)],
            ),
        );
        let c = Chain::from_access(&[p, root()]).unwrap();
        assert!(c.members[0].rules[0].exclusive);
        let refs = [
            tip("refs/heads/main", 'a'),
            tip("refs/heads/private/x", 'b'),
        ];
        let s = derive(&c, &refs, &mut no_reach, 200).unwrap();
        assert_ne!(
            s.assign["refs/heads/main"],
            s.assign["refs/heads/private/x"]
        );
    }

    #[test]
    fn regex_and_parameters_make_singletons_and_cap() {
        for pattern in [
            "^refs/heads/[a-z]+",
            "refs/users/${shardeduserid}",
            "refs/heads/x*",
        ] {
            let p = (
                "p".to_string(),
                access(Some(ALL_PROJECTS), "r1", &[(pattern, "g", "ALLOW", false)]),
            );
            let c = Chain::from_access(&[p, root()]).unwrap();
            assert!(c.has_opaque(), "{pattern}");
            let refs = [tip("refs/heads/a", 'a'), tip("refs/heads/b", 'b')];
            let s = derive(&c, &refs, &mut no_reach, 200).unwrap();
            assert_ne!(s.assign["refs/heads/a"], s.assign["refs/heads/b"]);
            assert_eq!(
                derive(&c, &refs, &mut no_reach, 1),
                Err(DeriveError::TooManyClasses { classes: 2, cap: 1 })
            );
        }
    }

    #[test]
    fn aliases_and_equal_reached_sets_materialize_one_tag_class() {
        let project = (
            "p".into(),
            access(
                Some(ALL_PROJECTS),
                "rev",
                &[("refs/heads/dev", "team", "ALLOW", false)],
            ),
        );
        let chain = Chain::from_access(&[project, root()]).unwrap();
        let mut refs = vec![tip("refs/heads/dev", 'a'), tip("refs/heads/main", 'b')];
        for i in 0..12 {
            refs.push(tip(&format!("refs/tags/v{i}"), ['c', 'd', 'e'][i % 3]));
        }
        TAG_CLASS_HASHES.with(|n| n.set(0));
        let structure = derive(&chain, &refs, &mut |_, _| Ok(true), 10).unwrap();
        assert_eq!(structure.tags.len(), 1);
        assert_eq!(structure.tags.values().next().unwrap().any_of.len(), 2);
        assert_eq!(TAG_CLASS_HASHES.with(|n| n.get()), 1);
    }

    #[test]
    fn classification_budget_checks_both_sides_of_the_graph_call() {
        let project = (
            "p".into(),
            access(
                Some(ALL_PROJECTS),
                "rev",
                &[("refs/heads/dev", "team", "ALLOW", false)],
            ),
        );
        let chain = Chain::from_access(&[project, root()]).unwrap();
        let refs = [
            tip("refs/heads/main", 'a'),
            tip("refs/tags/v1", 'a'),
            tip("refs/tags/v2", 'a'),
        ];
        let run = |limit| {
            let mut work = ClassWork::new();
            work.limit = limit;
            let mut asked = false;
            let result = derive_bounded(
                &chain,
                &refs,
                3,
                String::new(),
                &mut work,
                |groups, tags| {
                    asked = true;
                    Ok(Reached::from([(
                        tags[0].commit().clone(),
                        groups.keys().cloned().collect(),
                    )]))
                },
            );
            (result, work.used, asked)
        };
        let (complete, total, walked) = run(u64::MAX);
        assert!(complete.is_ok() && walked);
        let (early, _, walked) = run(1);
        assert!(matches!(
            early,
            Err(DeriveError::Held(
                super::super::StructureHold::ReachBudget { .. }
            ))
        ));
        assert!(!walked);
        let (late, _, walked) = run(total - 1);
        assert!(matches!(
            late,
            Err(DeriveError::Held(
                super::super::StructureHold::ReachBudget { .. }
            ))
        ));
        assert!(walked);
    }

    /// Tags: visible through any containing branch class; a tag contained
    /// by no indexed branch is in a class nobody can hold.
    #[test]
    fn tag_classes_follow_reachability() {
        let mono = (
            "monorepo".to_string(),
            access(
                Some(ALL_PROJECTS),
                "m1",
                &[("refs/heads/release/*", "contractors", "BLOCK", false)],
            ),
        );
        let c = Chain::from_access(&[mono, root()]).unwrap();
        let refs = [
            tip("refs/heads/main", 'a'),
            tip("refs/heads/release/1.0", 'b'),
            tip("refs/tags/v0.9", 'c'),
            tip("refs/tags/v1.0", 'd'),
            tip("refs/tags/orphan", 'e'),
        ];
        // v0.9 is on main (and so on release); v1.0 only on release.
        let mut reach = |t: &Oid, b: &Oid| -> Result<bool, String> {
            Ok(matches!(
                (t.as_str().as_bytes()[0], b.as_str().as_bytes()[0]),
                (b'c', b'a') | (b'c', b'b') | (b'd', b'b')
            ))
        };
        let s = derive(&c, &refs, &mut reach, 200).unwrap();
        let main = s.assign["refs/heads/main"].clone();
        let rel = s.assign["refs/heads/release/1.0"].clone();
        let v09 = s.assign["refs/tags/v0.9"].clone();
        let v10 = s.assign["refs/tags/v1.0"].clone();
        let orphan = s.assign["refs/tags/orphan"].clone();
        assert!(v09.starts_with("t:") && v10.starts_with("t:"));
        // A contractor: allowed on main only.
        let contractor = granted_classes(&s, &[main.clone()].into());
        assert!(contractor.contains(&v09));
        assert!(
            !contractor.contains(&v10),
            "v1.0 is reachable only from a blocked branch"
        );
        assert!(!contractor.contains(&orphan));
        let staff = granted_classes(&s, &[main, rel].into());
        assert!(staff.contains(&v10) && staff.contains(&v09) && !staff.contains(&orphan));
        // Probe keys a principal was not asked about grant nothing.
        assert!(granted_classes(&s, &["b:bogus".into()].into()).is_empty());
    }

    #[test]
    fn narrowed_tag_rules_intersect() {
        let p = (
            "p".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[("refs/tags/secret/*", "contractors", "BLOCK", false)],
            ),
        );
        let c = Chain::from_access(&[p, root()]).unwrap();
        let refs = [tip("refs/heads/main", 'a'), tip("refs/tags/secret/x", 'a')];
        let mut reach = |_: &Oid, _: &Oid| Ok(true);
        let s = derive(&c, &refs, &mut reach, 200).unwrap();
        let main = s.assign["refs/heads/main"].clone();
        let tag = s.assign["refs/tags/secret/x"].clone();
        let t = &s.tags[&tag];
        let own = t.also.clone().expect("narrowed tag needs its own class");
        assert!(s.probes.contains_key(&own));
        assert!(!granted_classes(&s, &[main.clone()].into()).contains(&tag));
        assert!(granted_classes(&s, &[main, own].into()).contains(&tag));
    }

    #[test]
    fn anonymous_allow_is_disclosed() {
        let p = (
            "oss-tool".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[("refs/*", "global:Anonymous-Users", "ALLOW", false)],
            ),
        );
        let c = Chain::from_access(&[p, root()]).unwrap();
        assert!(c.anonymous_read());
        assert!(!Chain::from_access(&[root()]).unwrap().anonymous_read());
    }

    /// R52 (backlog): in a chain with any opaque `read`/`owner` section
    /// (a regex, a `${…}` parameter, or a `*` not closing a `/`), every
    /// branch is its own probe class, so the class count is the branch
    /// count, which any branch creator controls. Past `max_probe_refs`
    /// (200) `derive` fails with `TooManyClasses` and the adapter answers
    /// `PermsUnreadable` for the whole project: no structure is committed,
    /// the host's repo sweep does not finish, and after a restart or an ACL
    /// change every reader's grants on the project are dropped at their
    /// next user sync (docs/status/hidden-activity-freeze.md, R52).
    ///
    /// The private-sandbox ACL below (each user reads only their own
    /// `sandbox/${username}/*`) is the canonical shape: a sandbox owner
    /// pushes 200 branches nobody else can see. State 1: `main` only.
    /// State 2: the 200 hidden sandbox branches. State 3: they are deleted.
    /// What decides the reader who sees only `main` (the derivation
    /// succeeds, `main`'s class, and that holding it grants `main`) must be
    /// identical in all three states.
    ///
    /// Unbuilt: written without a build (heavy-job rule); expected to fail
    /// in state 2 until the fix lands.
    #[test]
    #[ignore = "R52 phase B: in an opaque chain, derivation still refuses past max_probe_refs (phase A holds the last good structure instead; the Run-As listing waits for a live Gerrit)"]
    fn hidden_branches_never_take_a_visible_branch_out_of_reach() {
        let p = (
            "p".to_string(),
            access(
                Some(ALL_PROJECTS),
                "r1",
                &[(
                    "refs/heads/sandbox/${username}/*",
                    "global:Registered-Users",
                    "ALLOW",
                    false,
                )],
            ),
        );
        let c = Chain::from_access(&[p, root()]).unwrap();
        assert!(c.has_opaque());
        let reader = |hidden: usize| -> Option<(String, bool)> {
            let mut refs = vec![tip("refs/heads/main", 'a')];
            for i in 0..hidden {
                refs.push(tip(&format!("refs/heads/sandbox/mallory/b{i:03}"), 'b'));
            }
            refs.sort_by(|a, b| a.name.cmp(&b.name));
            let s = derive(&c, &refs, &mut no_reach, 200).ok()?;
            let main = s.assign.get("refs/heads/main")?.clone();
            let granted = granted_classes(&s, &BTreeSet::from([main.clone()]));
            let held = granted.contains(&main);
            Some((main, held))
        };
        let before = reader(0);
        assert!(
            before.as_ref().is_some_and(|(_, held)| *held),
            "control: main is in reach: {before:?}"
        );
        assert_eq!(reader(200), before, "state 2: hidden branches pushed");
        assert_eq!(reader(0), before, "state 3: hidden branches deleted");
    }
}

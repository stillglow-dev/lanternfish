//! Phase 2: cross-repo resolution (design §4.6, §6 step 5).
//!
//! Parsers settle what one snapshot can prove (path dependencies, workspace
//! members, reactor modules, `replace => ./dir`) and leave everything else
//! `Pending`. This pass is the only step that looks across repos. For each
//! dependency row, in order:
//!
//! 1. A parser verdict of `InternalResolved` stays. `Unresolved` stays too,
//!    except for a git specifier, which is step 2.
//! 2. A git specifier (Cargo `git+URL...` constraint, npm `git dependency:`)
//!    is matched against the canonical `clone_url` of every repo.
//!    A git-submodule row (`.gitmodules` + gitlink) resolves this way
//!    only: cross-repo on a clone-URL match, otherwise `External` with a
//!    reason (`res_reason`).
//! 3. A publication of the coordinate in the **same snapshot** makes the edge
//!    `InternalResolved` (Go multi-module repos, Cargo sibling crates,
//!    npm packages outside a workspace). Intra-repo edges never inflate
//!    `impact`.
//! 4. Publications in other repos: one repo gives `CrossRepo`, several give
//!    `Ambiguous` with every candidate ranked (see [`rank_candidates`]).
//! 5. Anything left is `External`.
//!
//! Only publications of [`ModuleRole::Primary`] modules enter the index, so
//! vendored copies, fixtures and examples can never become a source repo,
//! whatever a parser emitted. Suppressed publications are counted.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{
    Confidence, Coordinate, Ecosystem, ModuleIdx, ModuleRole, Resolution, canonical_git_url,
    name_error,
};
use crate::version::{Compat, Version, compat};
use crate::{Corpus, RepoMeta};

/// Repos that share history are copies of one project: forks, mirrors,
/// subtrees. Clusters come from static signals only: the manifest's pinned
/// commits and, read-only from the bare mirrors, each default branch's
/// first-parent root commit (see [`crate::History`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForkClusters {
    /// Each cluster's members, the presumed upstream first.
    pub clusters: Vec<Vec<String>>,
    by_repo: HashMap<String, usize>,
}

impl ForkClusters {
    /// Union repos that pin a common commit or whose default branches share
    /// a first-parent root commit. Members are ranked by [`upstream_order`]:
    /// the presumed upstream first.
    pub fn detect(repos: &[RepoMeta]) -> ForkClusters {
        let mut parent: Vec<usize> = (0..repos.len()).collect();
        fn find(p: &mut [usize], mut i: usize) -> usize {
            while p[i] != i {
                p[i] = p[p[i]];
                i = p[i];
            }
            i
        }
        let mut first_owner: HashMap<&str, usize> = HashMap::new();
        for (i, r) in repos.iter().enumerate() {
            // Root commits and pinned commits share one key space (both are
            // commit ids), which is what we want: a pinned root is a root.
            let keys = r
                .ref_commits
                .iter()
                .map(String::as_str)
                .chain(r.history.first_parent_root.as_deref());
            for c in keys {
                match first_owner.get(c) {
                    Some(&j) => {
                        let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                        if a != b {
                            parent[a] = b;
                        }
                    }
                    None => {
                        first_owner.insert(c, i);
                    }
                }
            }
        }
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for i in 0..repos.len() {
            let root = find(&mut parent, i);
            groups.entry(root).or_default().push(i);
        }
        let mut clusters: Vec<Vec<String>> = groups
            .into_values()
            .filter(|g| g.len() > 1)
            .map(|mut g| {
                g.sort_by(|&a, &b| upstream_order(&repos[a], &repos[b]));
                g.into_iter().map(|i| repos[i].repo_id.clone()).collect()
            })
            .collect();
        clusters.sort();
        let by_repo = clusters
            .iter()
            .enumerate()
            .flat_map(|(ci, c)| c.iter().map(move |r| (r.clone(), ci)))
            .collect();
        ForkClusters { clusters, by_repo }
    }

    /// Clusters as stored (each one's members, the presumed upstream first,
    /// clusters in sorted order as [`ForkClusters::detect`] leaves them).
    pub fn from_clusters(clusters: Vec<Vec<String>>) -> ForkClusters {
        let by_repo = clusters
            .iter()
            .enumerate()
            .flat_map(|(ci, c)| c.iter().map(move |r| (r.clone(), ci)))
            .collect();
        ForkClusters { clusters, by_repo }
    }

    /// The cluster a repo belongs to.
    pub fn cluster_of(&self, repo_id: &str) -> Option<usize> {
        self.by_repo.get(repo_id).copied()
    }

    /// Whether the repo is a non-upstream member of a cluster.
    pub fn is_fork(&self, repo_id: &str) -> bool {
        self.cluster_of(repo_id)
            .and_then(|c| self.clusters.get(c))
            .is_some_and(|c| c.first().map(String::as_str) != Some(repo_id))
    }
}

/// The fork-rank rule, presumed upstream first. This is the one rule; the
/// design doc (§4.6), `stats.md` and the status report quote it.
///
/// Every signal comes from **pinned** refs only ([`crate::History`]); at
/// query time the graph recomputes the clusters over the refs one caller
/// sees (R44), so a ref they cannot see never moves the rank.
///
/// 1. The **oldest pinned tag**: the upstream carries the release
///    history from its start, a fork begins tagging at or after the fork
///    point (redis 2010 < KeyDB 2019 < valkey 2024). A repo with no tags
///    ranks after every repo with one.
/// 2. The **newest release tag** among the pinned refs (upstreams keep
///    releasing; a fork that copied the tags freezes at the one it branched
///    from: google/leveldb 1.23 > Mojang/leveldb v1.20).
/// 3. The most **pinned tags**.
/// 4. The smallest **repo id**.
pub fn upstream_order(a: &RepoMeta, b: &RepoMeta) -> std::cmp::Ordering {
    let oldest = |r: &RepoMeta| r.history.oldest_tag_time.unwrap_or(i64::MAX);
    oldest(a)
        .cmp(&oldest(b))
        .then_with(|| newest_tag(b).cmp(&newest_tag(a)))
        .then_with(|| b.history.tag_count.cmp(&a.history.tag_count))
        .then_with(|| a.repo_id.cmp(&b.repo_id))
}

/// The highest version among a repo's pinned `refs/tags/*` names.
fn newest_tag(r: &RepoMeta) -> Option<Version> {
    r.ref_names
        .iter()
        .filter_map(|n| n.strip_prefix("refs/tags/"))
        .filter_map(Version::parse)
        .max()
}

/// A publisher of a coordinate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Snapshot index in the corpus.
    pub snap: usize,
    /// Publishing module.
    pub module: ModuleIdx,
    /// Index of the publication within its snapshot.
    pub publication: usize,
    /// Repo id.
    pub repo_id: String,
    /// Manifest path of the publishing module.
    pub manifest_path: String,
    /// Exact or inferred.
    pub confidence: Confidence,
    /// Published version at the branch HEAD.
    pub version: Option<String>,
    /// Whether the repo is a non-upstream fork-cluster member.
    pub is_fork: bool,
    /// Whether the publishing snapshot is its repo's default branch. With
    /// per-ref snapshots a repo publishes from many refs; the default
    /// branch's publication is the one a cross-repo edge points at.
    pub default_ref: bool,
}

/// Rank publishers (one per repo): the non-fork upstream first, then exact
/// before inferred, then by repo id.
pub fn rank_candidates(c: &mut [Candidate]) {
    c.sort_by(|a, b| {
        a.is_fork
            .cmp(&b.is_fork)
            .then_with(|| conf_rank(a.confidence).cmp(&conf_rank(b.confidence)))
            .then_with(|| a.repo_id.cmp(&b.repo_id))
    });
}

fn conf_rank(c: Confidence) -> u8 {
    match c {
        Confidence::Exact => 0,
        Confidence::Inferred => 1,
    }
}

/// How a row got its resolution, for the stats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Via {
    /// The parser proved it (path, workspace, reactor).
    Parser,
    /// A same-snapshot publication.
    SameSnapshot,
    /// The publication index.
    Index,
    /// A git specifier matched a clone URL.
    GitUrl,
    /// No publisher.
    NoPublisher,
}

/// What phase 2 adds to a dependency row, beyond its [`Resolution`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepAnnot {
    /// A pin (locked row or Go `// indirect` requirement) with no direct
    /// row for the same (module, coordinate): a transitive pin, kept out of
    /// `impact` edges.
    pub lock_only: bool,
    /// Declared/locked vs published@HEAD.
    pub compat: Compat,
    /// One-line explanation of `compat`.
    pub compat_note: Option<String>,
    /// Publishers: the target (internal / cross-repo) or every ambiguous
    /// candidate, best first.
    pub candidates: Vec<Candidate>,
    /// Same-snapshot target module of an `InternalResolved` row.
    pub internal_module: Option<ModuleIdx>,
    /// How it was decided.
    pub via: Via,
    /// Why an `External` git-submodule row names no corpus repo (stored as
    /// `res_reason`); `None` for every other row.
    pub external_reason: Option<String>,
}

/// The result of phase 2.
#[derive(Debug, Clone, Default)]
pub struct Resolved {
    /// Per snapshot, per dependency row.
    pub annots: Vec<Vec<DepAnnot>>,
    /// Per snapshot, per publication: whether it entered the index.
    pub indexed: Vec<Vec<bool>>,
    /// Publications left out of the index, by the module role that caused it.
    pub suppressed_by_role: BTreeMap<String, usize>,
    /// Fork clusters.
    pub forks: ForkClusters,
}

fn role_name(r: ModuleRole) -> &'static str {
    match r {
        ModuleRole::Primary => "primary",
        ModuleRole::Fixture => "fixture",
        ModuleRole::Vendored => "vendored",
        ModuleRole::Example => "example",
        ModuleRole::BuildLogic => "build-logic",
    }
}

/// The repo URL a git dependency specifier points at, if the row is one.
fn git_spec_url(eco: Ecosystem, target: &Resolution, constraint: Option<&str>) -> Option<String> {
    if let Resolution::Unresolved { reason } = target {
        return reason
            .strip_prefix("git dependency: ")
            .map(canonical_git_url);
    }
    if eco != Ecosystem::Cargo || !matches!(target, Resolution::Pending) {
        return None;
    }
    let rest = constraint?.strip_prefix("git+")?;
    Some(canonical_git_url(
        rest.split(['?', '#']).next().unwrap_or(rest),
    ))
}

/// The repos by canonical clone URL, each list in the order of `repos`. Several
/// can have the same one: servers on one host that differ in the scheme or the
/// port, or a manifest that names a repo twice. No URL is not one.
pub fn repos_by_url(repos: &[crate::RepoMeta]) -> HashMap<String, Vec<usize>> {
    let mut out: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, r) in repos.iter().enumerate() {
        let url = canonical_git_url(&r.clone_url);
        if !url.is_empty() {
            out.entry(url).or_default().push(i);
        }
    }
    out
}

/// Run phase 2 over the corpus, rewriting every `Pending` row.
pub fn resolve(corpus: &mut Corpus) -> Resolved {
    let forks = ForkClusters::detect(&corpus.repos);
    let mut suppressed_by_role: BTreeMap<String, usize> = BTreeMap::new();

    // 1. The publication index, primary modules only.
    let mut index: HashMap<Coordinate, Vec<Candidate>> = HashMap::new();
    let default_of: HashMap<&str, &str> = corpus
        .repos
        .iter()
        .map(|r| (r.repo_id.as_str(), r.default_branch.as_str()))
        .collect();
    let mut indexed = Vec::with_capacity(corpus.snapshots.len());
    for (si, s) in corpus.snapshots.iter().enumerate() {
        let repo = &s.snapshot.repo_id;
        let mut flags = Vec::with_capacity(s.output.publications.len());
        for (pi, p) in s.output.publications.iter().enumerate() {
            let Some(m) = s.output.modules.get(p.module.0 as usize) else {
                flags.push(false);
                continue;
            };
            if m.role != ModuleRole::Primary {
                *suppressed_by_role
                    .entry(role_name(m.role).to_string())
                    .or_default() += 1;
                flags.push(false);
                continue;
            }
            // A malformed name is never a source.
            if name_error(p.coordinate.ecosystem, &p.coordinate.name).is_some() {
                *suppressed_by_role
                    .entry("invalid-name".to_string())
                    .or_default() += 1;
                flags.push(false);
                continue;
            }
            flags.push(true);
            index
                .entry(p.coordinate.clone())
                .or_default()
                .push(Candidate {
                    snap: si,
                    module: p.module,
                    publication: pi,
                    repo_id: repo.clone(),
                    manifest_path: m.manifest_path.clone(),
                    confidence: p.confidence,
                    version: p.version.clone(),
                    is_fork: forks.is_fork(repo),
                    default_ref: default_of.get(repo.as_str()).copied()
                        == Some(s.snapshot.ref_name.as_str()),
                });
        }
        indexed.push(flags);
    }

    // Of several repos with one URL a row holds the first one; for a query it
    // stands for all of them (`repo_same_url`, [`crate::query`]). Only a repo
    // that names itself is meant alone.
    let by_url = repos_by_url(&corpus.repos);
    let own_url: HashMap<String, String> = by_url
        .iter()
        .flat_map(|(url, of)| of.iter().map(move |&i| (i, url)))
        .map(|(i, url)| (corpus.repos[i].repo_id.clone(), url.clone()))
        .collect();
    let repo_of = |repos: &[crate::RepoMeta], from: &str, url: &str| -> Option<String> {
        if own_url.get(from).is_some_and(|own| own == url) {
            return Some(from.to_string());
        }
        let first = by_url.get(url)?.first()?;
        Some(repos.get(*first)?.repo_id.clone())
    };

    // 2. Rewrite every row.
    let mut annots = Vec::with_capacity(corpus.snapshots.len());
    for si in 0..corpus.snapshots.len() {
        let snap_repo = corpus.snapshots[si].snapshot.repo_id.clone();
        let declared: HashSet<(ModuleIdx, Coordinate)> = corpus.snapshots[si]
            .output
            .dependencies
            .iter()
            .filter(|d| !d.source.is_pin())
            .map(|d| (d.module, d.coordinate.clone()))
            .collect();
        let n = corpus.snapshots[si].output.dependencies.len();
        let mut out = Vec::with_capacity(n);
        for di in 0..n {
            let d = &corpus.snapshots[si].output.dependencies[di];
            let lock_only =
                d.source.is_pin() && !declared.contains(&(d.module, d.coordinate.clone()));
            let mut annot = DepAnnot {
                lock_only,
                compat: Compat::Unknown,
                compat_note: None,
                candidates: Vec::new(),
                internal_module: None,
                via: Via::Parser,
                external_reason: None,
            };
            if d.coordinate.ecosystem == Ecosystem::GitSubmodule {
                let t =
                    resolve_gitlink(&d.target, &d.coordinate.name, &snap_repo, &mut annot, |u| {
                        repo_of(&corpus.repos, &snap_repo, u)
                    });
                corpus.snapshots[si].output.dependencies[di].target = t;
                out.push(annot);
                continue;
            }
            let constraint = d.constraint.as_ref().map(|c| c.raw.clone());
            let git_url = git_spec_url(d.coordinate.ecosystem, &d.target, constraint.as_deref());
            let pubs = index.get(&d.coordinate);
            let new_target = match (&d.target, git_url) {
                (Resolution::InternalResolved { module }, _) => {
                    annot.internal_module = Some(*module);
                    annot.candidates = pubs
                        .map(|c| {
                            c.iter()
                                .filter(|c| c.snap == si && c.module == *module)
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    None
                }
                (_, Some(url)) => {
                    annot.via = Via::GitUrl;
                    match repo_of(&corpus.repos, &snap_repo, &url) {
                        Some(repo) => {
                            // A repo that names itself by URL: only what the
                            // snapshot publishes itself makes it internal.
                            let itself = repo == snap_repo;
                            let publisher = pubs.and_then(|c| {
                                c.iter()
                                    .filter(|c| c.repo_id == repo)
                                    .find(|c| !itself || c.snap == si)
                            });
                            if let Some(p) = publisher {
                                annot.candidates = vec![p.clone()];
                            }
                            if itself {
                                match publisher {
                                    Some(p) => {
                                        annot.internal_module = Some(p.module);
                                        Some(Resolution::InternalResolved { module: p.module })
                                    }
                                    None => matches!(d.target, Resolution::Pending)
                                        .then_some(Resolution::External),
                                }
                            } else {
                                Some(Resolution::CrossRepo {
                                    manifest_path: publisher
                                        .map(|c| c.manifest_path.clone())
                                        .unwrap_or_default(),
                                    repo_id: repo,
                                })
                            }
                        }
                        None => {
                            annot.via = Via::NoPublisher;
                            Some(Resolution::External)
                        }
                    }
                }
                (Resolution::Unresolved { .. }, None) => None,
                // Not a well-formed name: never assumed to be a registry
                // package.
                (Resolution::Pending | Resolution::External, None)
                    if name_error(d.coordinate.ecosystem, &d.coordinate.name).is_some() =>
                {
                    let why =
                        name_error(d.coordinate.ecosystem, &d.coordinate.name).unwrap_or_default();
                    Some(Resolution::Unresolved {
                        reason: format!("malformed {} coordinate: {why}", d.coordinate.ecosystem),
                    })
                }
                (Resolution::Pending, None)
                | (
                    Resolution::CrossRepo { .. }
                    | Resolution::External
                    | Resolution::Ambiguous { .. },
                    None,
                ) => Some(resolve_by_index(si, &snap_repo, pubs, &mut annot)),
            };
            if let Some(t) = new_target {
                corpus.snapshots[si].output.dependencies[di].target = t;
            }
            let d = &corpus.snapshots[si].output.dependencies[di];
            if let Some(best) = annot.candidates.first() {
                let (c, note) = compat(
                    d.coordinate.ecosystem,
                    d.constraint.as_ref().map(|c| c.raw.as_str()),
                    d.locked_version.as_deref(),
                    best.version.as_deref(),
                );
                annot.compat = c;
                annot.compat_note = note;
            }
            out.push(annot);
        }
        annots.push(out);
    }

    Resolved {
        annots,
        indexed,
        suppressed_by_role,
        forks,
    }
}

/// A git-submodule row (see [`crate::gitlink`]) resolves by clone URL only,
/// never through the publication index: another corpus repo whose
/// canonical `clone_url` is the coordinate makes it `CrossRepo` (there is
/// no publishing module, so `manifest_path` is empty). Everything else is
/// `External` with a reason: a URL the parser could not normalise (its
/// `Unresolved` reason), the superproject's own URL, or a URL no corpus
/// repo has.
fn resolve_gitlink(
    target: &Resolution,
    url: &str,
    snap_repo: &str,
    annot: &mut DepAnnot,
    repo_of: impl Fn(&str) -> Option<String>,
) -> Resolution {
    annot.via = Via::NoPublisher;
    if let Resolution::Unresolved { reason } = target {
        annot.external_reason = Some(reason.clone());
        return Resolution::External;
    }
    match repo_of(url) {
        Some(repo) if repo == snap_repo => {
            annot.via = Via::GitUrl;
            annot.external_reason = Some(crate::gitlink::SELF_URL.into());
            Resolution::External
        }
        Some(repo) => {
            annot.via = Via::GitUrl;
            Resolution::CrossRepo {
                repo_id: repo,
                manifest_path: String::new(),
            }
        }
        None => {
            annot.external_reason = Some(crate::gitlink::NO_CORPUS_REPO.into());
            Resolution::External
        }
    }
}

fn resolve_by_index(
    si: usize,
    snap_repo: &str,
    pubs: Option<&Vec<Candidate>>,
    annot: &mut DepAnnot,
) -> Resolution {
    let Some(pubs) = pubs else {
        annot.via = Via::NoPublisher;
        return Resolution::External;
    };
    // Same snapshot: internal, best module first.
    let mut same: Vec<&Candidate> = pubs.iter().filter(|c| c.snap == si).collect();
    if !same.is_empty() {
        same.sort_by(|a, b| best_module_order(a, b));
        annot.via = Via::SameSnapshot;
        annot.internal_module = Some(same[0].module);
        annot.candidates = vec![same[0].clone()];
        return Resolution::InternalResolved {
            module: same[0].module,
        };
    }
    // Other repos (other snapshots of the same repo are not a source), one
    // candidate per repo: its default branch's publication when it has one,
    // so many refs of a publisher never make a row ambiguous.
    let mut per_repo: BTreeMap<&str, Vec<&Candidate>> = BTreeMap::new();
    for c in pubs.iter().filter(|c| c.repo_id != snap_repo) {
        per_repo.entry(c.repo_id.as_str()).or_default().push(c);
    }
    let mut cands: Vec<Candidate> = per_repo
        .into_values()
        .filter_map(|mut v| {
            v.sort_by(|a, b| {
                b.default_ref
                    .cmp(&a.default_ref)
                    .then_with(|| best_module_order(a, b))
            });
            v.first().map(|c| (*c).clone())
        })
        .collect();
    annot.via = Via::Index;
    match cands.len() {
        0 => {
            annot.via = Via::NoPublisher;
            Resolution::External
        }
        1 => {
            let c = cands.remove(0);
            let r = Resolution::CrossRepo {
                repo_id: c.repo_id.clone(),
                manifest_path: c.manifest_path.clone(),
            };
            annot.candidates = vec![c];
            r
        }
        _ => {
            rank_candidates(&mut cands);
            let r = Resolution::Ambiguous {
                candidates: cands
                    .iter()
                    .map(|c| (c.repo_id.clone(), c.manifest_path.clone()))
                    .collect(),
            };
            annot.candidates = cands;
            r
        }
    }
}

fn best_module_order(a: &Candidate, b: &Candidate) -> std::cmp::Ordering {
    conf_rank(a.confidence)
        .cmp(&conf_rank(b.confidence))
        .then_with(|| a.manifest_path.len().cmp(&b.manifest_path.len()))
        .then_with(|| a.manifest_path.cmp(&b.manifest_path))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::model::{
        BuildSystem, Constraint, DepSource, Dependency, Module, Provenance, Publication, Scope,
        SnapshotId,
    };
    use crate::parser::ParseOutput;
    use crate::{RepoMeta, SnapshotResult};

    fn prov(path: &str) -> Provenance {
        Provenance {
            path: path.into(),
            line: Some(1),
            blob_oid: "b".into(),
        }
    }

    fn module(eco: Ecosystem, manifest: &str, role: ModuleRole) -> Module {
        Module {
            ecosystem: eco,
            build_system: BuildSystem::Npm,
            path: crate::parser::dirname(manifest).into(),
            manifest_path: manifest.into(),
            name: None,
            role,
            parent: None,
            provenance: prov(manifest),
        }
    }

    fn publication(m: u32, c: &Coordinate, v: &str, conf: Confidence) -> Publication {
        Publication {
            module: ModuleIdx(m),
            coordinate: c.clone(),
            version: Some(v.into()),
            confidence: conf,
            provenance: prov("p"),
        }
    }

    fn dep(m: u32, c: &Coordinate, constraint: &str, source: DepSource) -> Dependency {
        Dependency {
            published: None,
            module: ModuleIdx(m),
            coordinate: c.clone(),
            raw_name: c.name.clone(),
            constraint: Some(Constraint {
                raw: constraint.into(),
                parsed: true,
            }),
            locked_version: None,
            scope: Scope::Compile,
            source,
            target: Resolution::Pending,
            provenance: prov("package.json"),
        }
    }

    fn snap(repo: &str, out: ParseOutput) -> SnapshotResult {
        SnapshotResult {
            snapshot: SnapshotId {
                repo_id: repo.into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".into(),
            },
            files_read: BTreeMap::new(),
            bytes_read: 0,
            output: out,
            facts: Default::default(),
        }
    }

    /// Commit `x` is pinned as `refs/tags/<n>` where `n` is its position
    /// (`v1.<n>` for the second and later), so later commits are newer tags.
    fn meta(repo: &str, commits: &[&str]) -> RepoMeta {
        let ref_names = (0..commits.len())
            .map(|i| match i {
                0 => "refs/heads/main".to_string(),
                _ => format!("refs/tags/v1.{}", u32::from(commits[i].as_bytes()[0])),
            })
            .collect();
        RepoMeta {
            repo_id: repo.into(),
            clone_url: format!("https://{repo}.git"),
            ref_commits: commits.iter().map(|c| c.to_string()).collect(),
            ref_names,
            default_branch: "refs/heads/main".into(),
            history: Default::default(),
        }
    }

    #[test]
    fn fork_clusters_from_shared_commits() {
        let f = ForkClusters::detect(&[
            meta("github.com/a-fork/leveldb", &["a", "b"]),
            meta("github.com/google/leveldb", &["a", "c"]),
            meta("github.com/other/x", &["z"]),
        ]);
        assert_eq!(
            f.clusters,
            [vec![
                "github.com/google/leveldb".to_string(),
                "github.com/a-fork/leveldb".to_string()
            ]]
        );
        assert!(f.is_fork("github.com/a-fork/leveldb"));
        assert!(!f.is_fork("github.com/google/leveldb"));
        assert!(!f.is_fork("github.com/other/x"));
    }

    fn with_history(mut m: RepoMeta, root: &str, oldest_tag: Option<i64>, tags: usize) -> RepoMeta {
        m.history = crate::History {
            first_parent_root: Some(root.into()),
            oldest_tag_time: oldest_tag,
            tag_count: tags,
            ..Default::default()
        };
        m
    }

    /// redis / valkey / KeyDB shape: no pinned commit in common, one
    /// first-parent root. The upstream is the one whose tags start earliest,
    /// whatever the repo ids or the newest tag say.
    #[test]
    fn fork_clusters_from_a_shared_first_parent_root() {
        let f = ForkClusters::detect(&[
            with_history(
                meta("github.com/valkey-io/valkey", &["v"]),
                "r0",
                Some(1_704_000_000),
                69,
            ),
            with_history(
                meta("github.com/Snapchat/KeyDB", &["k"]),
                "r0",
                Some(1_551_000_000),
                29,
            ),
            with_history(
                meta("github.com/redis/redis", &["r"]),
                "r0",
                Some(1_264_000_000),
                427,
            ),
            // Shares a pinned commit with nothing and has its own root.
            with_history(meta("github.com/other/x", &["x"]), "r1", Some(1), 5),
        ]);
        assert_eq!(
            f.clusters,
            [vec![
                "github.com/redis/redis".to_string(),
                "github.com/Snapchat/KeyDB".to_string(),
                "github.com/valkey-io/valkey".to_string(),
            ]]
        );
        assert!(!f.is_fork("github.com/redis/redis"));
        assert!(f.is_fork("github.com/valkey-io/valkey"));
        assert_eq!(f.cluster_of("github.com/other/x"), None);
    }

    /// leveldb shape: the fork copied the upstream's tags (same oldest tag),
    /// so the newest pinned release tag decides; an untagged subtree copy
    /// ranks last.
    #[test]
    fn fork_rank_ties_fall_to_the_newest_release_tag_then_tag_count() {
        let f = ForkClusters::detect(&[
            with_history(
                meta("github.com/bitcoin-core/leveldb-subtree", &["s"]),
                "l0",
                None,
                0,
            ),
            with_history(
                meta("github.com/Mojang/leveldb", &["m", "\x14"]),
                "l0",
                Some(1_333_000_000),
                18,
            ),
            with_history(
                meta("github.com/google/leveldb", &["g", "\x17"]),
                "l0",
                Some(1_333_000_000),
                21,
            ),
        ]);
        assert_eq!(
            f.clusters[0],
            [
                "github.com/google/leveldb",
                "github.com/Mojang/leveldb",
                "github.com/bitcoin-core/leveldb-subtree",
            ]
        );
        // Equal tags everywhere: the mirror's tag count, then the repo id.
        let a = with_history(meta("h/a", &["a"]), "z", Some(5), 1);
        let b = with_history(meta("h/b", &["b"]), "z", Some(5), 2);
        assert_eq!(upstream_order(&a, &b), std::cmp::Ordering::Greater);
        let b1 = with_history(meta("h/b", &["b"]), "z", Some(5), 1);
        assert_eq!(upstream_order(&a, &b1), std::cmp::Ordering::Less);
    }

    #[test]
    fn resolves_internal_cross_ambiguous_external_and_suppresses_vendored() {
        let lib = Coordinate::new(Ecosystem::Npm, "lib");
        let sib = Coordinate::new(Ecosystem::Npm, "sib");
        let ext = Coordinate::new(Ecosystem::Npm, "left-pad");
        let dup = Coordinate::new(Ecosystem::Npm, "dup");
        // app: depends on lib (cross-repo), sib (same repo), left-pad (none),
        // dup (two publishers: an upstream and its fork), and vendors lib.
        let app = ParseOutput {
            modules: vec![
                module(Ecosystem::Npm, "package.json", ModuleRole::Primary),
                module(Ecosystem::Npm, "pkgs/sib/package.json", ModuleRole::Primary),
                module(
                    Ecosystem::Npm,
                    "node_modules/lib/package.json",
                    ModuleRole::Vendored,
                ),
            ],
            publications: vec![
                publication(1, &sib, "1.0.0", Confidence::Exact),
                publication(2, &lib, "0.1.0", Confidence::Exact),
            ],
            dependencies: vec![
                dep(0, &lib, "^1.2.0", DepSource::Declared),
                dep(0, &sib, "^1", DepSource::Declared),
                dep(0, &ext, "^1", DepSource::Declared),
                dep(0, &dup, "^2", DepSource::Declared),
                dep(0, &ext, "1.3.0", DepSource::Locked),
                dep(
                    0,
                    &Coordinate::new(Ecosystem::Npm, "transitive"),
                    "1.0.0",
                    DepSource::Locked,
                ),
                // A Go-style `// indirect` pin: lock_only without a direct row.
                dep(
                    0,
                    &Coordinate::new(Ecosystem::Npm, "indirect-only"),
                    "1.0.0",
                    DepSource::Indirect,
                ),
                dep(0, &lib, "1.2.0", DepSource::Indirect),
            ],
            diagnostics: vec![],
            dev_dependency: vec![],
        };
        let lib_repo = ParseOutput {
            modules: vec![module(Ecosystem::Npm, "package.json", ModuleRole::Primary)],
            publications: vec![publication(0, &lib, "2.0.0", Confidence::Exact)],
            ..ParseOutput::default()
        };
        let up = ParseOutput {
            modules: vec![module(Ecosystem::Npm, "package.json", ModuleRole::Primary)],
            publications: vec![publication(0, &dup, "2.1.0", Confidence::Inferred)],
            ..ParseOutput::default()
        };
        let mut corpus = Corpus {
            repos: vec![
                meta("h/app", &["1"]),
                meta("h/lib", &["2"]),
                meta("h/a-fork", &["3"]),
                meta("h/z-up", &["3", "4"]),
            ],
            snapshots: vec![
                snap("h/app", app),
                snap("h/lib", lib_repo),
                snap("h/a-fork", up.clone()),
                snap("h/z-up", up),
            ],
            repos_without_default_ref: vec![],
            history_unavailable: vec![],
        };
        let r = resolve(&mut corpus);
        assert_eq!(r.suppressed_by_role.get("vendored"), Some(&1));
        assert_eq!(r.indexed[0], [true, false]);
        let deps = &corpus.snapshots[0].output.dependencies;
        assert_eq!(
            deps[0].target,
            Resolution::CrossRepo {
                repo_id: "h/lib".into(),
                manifest_path: "package.json".into()
            }
        );
        assert_eq!(r.annots[0][0].compat, Compat::Outside);
        assert_eq!(
            deps[1].target,
            Resolution::InternalResolved {
                module: ModuleIdx(1)
            }
        );
        assert_eq!(r.annots[0][1].compat, Compat::Satisfies);
        assert_eq!(deps[2].target, Resolution::External);
        // The upstream (it alone has a pinned release tag; no mirror history
        // here, so fork-rank rule 2 decides) ranks first although its id
        // sorts last.
        assert_eq!(
            deps[3].target,
            Resolution::Ambiguous {
                candidates: vec![
                    ("h/z-up".into(), "package.json".into()),
                    ("h/a-fork".into(), "package.json".into())
                ]
            }
        );
        assert!(!r.annots[0][4].lock_only);
        assert!(r.annots[0][5].lock_only);
        assert!(r.annots[0][6].lock_only, "indirect with no direct row");
        assert!(!r.annots[0][7].lock_only, "indirect next to a direct row");
        assert!(deps.iter().all(|d| d.target != Resolution::Pending));
    }

    #[test]
    fn malformed_names_are_unresolved_not_external() {
        let bad = [
            Coordinate {
                ecosystem: Ecosystem::Maven,
                name: ":".into(),
            },
            Coordinate {
                ecosystem: Ecosystem::Maven,
                name: "&g;:x".into(),
            },
            Coordinate {
                ecosystem: Ecosystem::Nuget,
                name: String::new(),
            },
            Coordinate {
                ecosystem: Ecosystem::Go,
                name: "(".into(),
            },
        ];
        let good = Coordinate::new(Ecosystem::Npm, "left-pad");
        let mut deps: Vec<Dependency> = bad
            .iter()
            .map(|c| dep(0, c, "1", DepSource::Declared))
            .collect();
        deps.push(dep(0, &good, "1", DepSource::Declared));
        let app = ParseOutput {
            modules: vec![module(Ecosystem::Npm, "package.json", ModuleRole::Primary)],
            dependencies: deps,
            ..ParseOutput::default()
        };
        // A publisher with a malformed name never enters the index.
        let other = ParseOutput {
            modules: vec![module(Ecosystem::Maven, "pom.xml", ModuleRole::Primary)],
            publications: vec![publication(0, &bad[1], "1", Confidence::Exact)],
            ..ParseOutput::default()
        };
        let mut corpus = Corpus {
            repos: vec![meta("h/app", &["1"]), meta("h/other", &["2"])],
            snapshots: vec![snap("h/app", app), snap("h/other", other)],
            repos_without_default_ref: vec![],
            history_unavailable: vec![],
        };
        let r = resolve(&mut corpus);
        let deps = &corpus.snapshots[0].output.dependencies;
        for d in &deps[..4] {
            match &d.target {
                Resolution::Unresolved { reason } => {
                    assert!(reason.starts_with("malformed"), "{reason}")
                }
                t => panic!("{:?} -> {t:?}", d.coordinate),
            }
        }
        assert_eq!(deps[4].target, Resolution::External);
        assert_eq!(r.indexed[1], [false]);
        assert_eq!(r.suppressed_by_role.get("invalid-name"), Some(&1));
    }

    /// Two refs of a repo that names itself by URL. Only the one that
    /// publishes the crate has it as a module of its own; the other one does
    /// not get a module, nor a version, of the first.
    #[test]
    fn a_repo_that_names_itself_has_only_the_modules_of_its_snapshot() {
        let lib = Coordinate::new(Ecosystem::Cargo, "lib");
        let by_url = || {
            let mut d = dep(0, &lib, "git+https://h/app.git", DepSource::Declared);
            d.constraint.as_mut().unwrap().parsed = false;
            d
        };
        let with = ParseOutput {
            modules: vec![
                module(Ecosystem::Cargo, "Cargo.toml", ModuleRole::Primary),
                module(Ecosystem::Cargo, "lib/Cargo.toml", ModuleRole::Primary),
            ],
            publications: vec![publication(1, &lib, "4.0.0", Confidence::Exact)],
            dependencies: vec![by_url()],
            ..ParseOutput::default()
        };
        let without = ParseOutput {
            modules: vec![module(Ecosystem::Cargo, "Cargo.toml", ModuleRole::Primary)],
            dependencies: vec![by_url()],
            ..ParseOutput::default()
        };
        for first in [true, false] {
            let mut other = snap("h/app", with.clone());
            other.snapshot.ref_name = "refs/heads/other".into();
            let main = snap("h/app", without.clone());
            let snapshots = match first {
                true => vec![other, main],
                false => vec![main, other],
            };
            let mut corpus = Corpus {
                repos: vec![meta("h/app", &["1"])],
                snapshots,
                repos_without_default_ref: vec![],
                history_unavailable: vec![],
            };
            let r = resolve(&mut corpus);
            let (o, m) = if first { (0, 1) } else { (1, 0) };
            let target = |s: usize| &corpus.snapshots[s].output.dependencies[0].target;
            let module = ModuleIdx(1);
            assert_eq!(*target(o), Resolution::InternalResolved { module });
            assert_eq!(*target(m), Resolution::External);
            assert_eq!(r.annots[m][0].internal_module, None);
            assert!(r.annots[m][0].candidates.is_empty());
        }
    }

    #[test]
    fn git_specs_match_clone_urls() {
        let c = Coordinate::new(Ecosystem::Cargo, "serde");
        let mut d = dep(
            0,
            &c,
            "git+https://github.com/serde-rs/serde?branch=master",
            DepSource::Declared,
        );
        d.constraint.as_mut().unwrap().parsed = false;
        let mut js = dep(
            0,
            &Coordinate::new(Ecosystem::Npm, "x"),
            "github:a/b",
            DepSource::Declared,
        );
        js.target = Resolution::Unresolved {
            reason: "git dependency: github.com/nobody/x".into(),
        };
        let app = ParseOutput {
            modules: vec![module(Ecosystem::Cargo, "Cargo.toml", ModuleRole::Primary)],
            dependencies: vec![d, js],
            ..ParseOutput::default()
        };
        let mut corpus = Corpus {
            repos: vec![
                meta("h/app", &["1"]),
                meta("github.com/serde-rs/serde", &["2"]),
            ],
            snapshots: vec![snap("h/app", app)],
            repos_without_default_ref: vec![],
            history_unavailable: vec![],
        };
        let r = resolve(&mut corpus);
        let deps = &corpus.snapshots[0].output.dependencies;
        assert_eq!(
            deps[0].target,
            Resolution::CrossRepo {
                repo_id: "github.com/serde-rs/serde".into(),
                manifest_path: String::new()
            }
        );
        assert_eq!(r.annots[0][0].via, Via::GitUrl);
        assert_eq!(deps[1].target, Resolution::External);
    }
}

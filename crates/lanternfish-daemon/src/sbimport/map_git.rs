//! Generic git connections → one `kind = "plain_git"` host per URL origin
//! (design `sb-import.md` §5.8). Local (`file://`) and `http://`
//! repositories are refused; every repository is private with no grants.

use lanternfish_scm::policy::{PolicyDoc, PolicySet};

use super::glob::{self, Flags, PGlob};
use super::model::{HostPlan, Item};
use super::walk::{self, Node};
use super::{Cx, State, https_url, out, revisions, url_secret};
use crate::config::{HostConfig, PlainRepoConfig, RepoVisibilityConfig};

const KEYS: &[&str] = &[
    "type",
    "url",
    "revisions",
    "enforcePermissions",
    "enforcePermissionsForPublicRepos",
];

/// One accepted repository.
pub(crate) struct GitRepo {
    origin: String,
    authority: String,
    path: PGlob,
    url: String,
    refs: Vec<PGlob>,
    /// `refs.max_refs` as [`revisions`] decided it (the source's
    /// 64-revision cut, when patterns were given and caps apply).
    max_refs: Option<usize>,
}

/// The `config.rs` `valid_repo_path` rule, plus: no character the policy
/// glob would treat as special or refuse (the per-repo policy matches the
/// path as a glob, §5.8).
fn repo_path_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        && !s.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\')
        })
        && lanternfish_scm::policy::Glob::parse(s).is_ok()
}

pub(super) fn map<'a>(cx: &mut Cx<'a>, n: &Node<'a>) -> Option<GitRepo> {
    cx.unknown(n, KEYS);
    for k in ["enforcePermissions", "enforcePermissionsForPublicRepos"] {
        if let Some(e) = n.get(k) {
            cx.not_tr(
                &e.ptr,
                "plain-git repositories have no host permissions; readers are set by [[grant]] or \
                 visibility",
            );
        }
    }
    let Some(u) = n.get("url") else {
        cx.refuse(&cx.ptr.clone(), "url is required for a git connection");
        return None;
    };
    let Some(s) = u.str() else {
        cx.refuse(&u.ptr, "expected a URL string");
        return None;
    };
    if let Some(why) = url_secret(cx, &u) {
        cx.refuse(&u.ptr, why);
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("file://") {
        cx.refuse(
            &u.ptr,
            "local repositories are not supported; serve them over https (the path is never \
             read or expanded)",
        );
        return None;
    }
    let url = https_url(cx, &u, true)?;
    let path = url.path.trim_start_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).to_string();
    let Some(path) = PGlob::url_path(&path).filter(|_| repo_path_ok(&path)) else {
        cx.refuse(
            &u.ptr,
            "the repository path is not one lanternfish accepts (empty, ., .., spaces, a glob \
             character, or an invisible or format character)",
        );
        return None;
    };
    // The output-string choke point (§10.4): the URL and path are written
    // as given, so both must pass their field checks.
    if let Err(why) =
        out::check_str(out::Field::Url, s).and_then(|()| out::check_str(out::Field::Path, &path))
    {
        cx.refuse(
            &u.ptr,
            format!("the repository URL cannot be written safely: {why}"),
        );
        return None;
    }
    if url.origin.contains(['[', ']']) {
        cx.refuse(
            &u.ptr,
            "an IPv6 literal host is not supported for plain git here",
        );
        return None;
    }
    let shown = if walk::echo_safe(&path) {
        format!("repository {}/{path}", url.origin)
    } else {
        "repository".to_string()
    };
    cx.ok(&u.ptr, format!("{shown} -> [[host.repo]]"));
    cx.differs(
        &u.ptr,
        "visibility = \"private\" with no grants: nobody reads it until you add [[grant]]s or set \
         visibility (OD12)",
    );
    let revs = revisions(
        cx,
        n.get("revisions"),
        lanternfish_scm::caps::HostKind::PlainGit,
    );
    Some(GitRepo {
        origin: url.origin.clone(),
        authority: url.authority.clone(),
        path,
        url: s.to_string(),
        refs: revs.conn,
        max_refs: revs.max_refs,
    })
}

impl GitRepo {
    /// The URL origin: one plain-git host per origin (§5.8).
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }
    /// The base of its host id: `git-<origin host with . and : as ->`.
    pub(crate) fn host_base(&self) -> String {
        format!("git-{}", self.authority)
            .chars()
            .map(|c| if c == '.' || c == ':' { '-' } else { c })
            .collect()
    }
}

struct GitHost {
    id: String,
    origin: String,
    /// (path, url, refs.include, refs.max_refs)
    repos: Vec<(PGlob, String, Vec<PGlob>, Option<usize>)>,
    conns: Vec<String>,
}

/// Plain-git hosts, by origin, in the order first met.
#[derive(Default)]
pub(crate) struct Acc {
    hosts: Vec<GitHost>,
}

impl Acc {
    /// Add an accepted repository to the host of its origin, which gets
    /// `id` when it is new; returns the host's id.
    pub(crate) fn add(&mut self, cx: &mut Cx<'_>, r: GitRepo, id: String) -> String {
        let i = match self.hosts.iter().position(|h| h.origin == r.origin) {
            Some(i) => i,
            None => {
                self.hosts.push(GitHost {
                    id,
                    origin: r.origin.clone(),
                    repos: Vec::new(),
                    conns: Vec::new(),
                });
                self.hosts.len() - 1
            }
        };
        let h = &mut self.hosts[i];
        if !h.conns.contains(&cx.label) {
            h.conns.push(cx.label.clone());
        }
        match h.repos.iter_mut().find(|x| x.0 == r.path) {
            Some(x) => {
                for g in r.refs {
                    if !x.2.contains(&g) {
                        x.2.push(g);
                    }
                }
                // Same revisions (others are refused), so the same cap.
                x.3 = x.3.or(r.max_refs);
                cx.differs(
                    &cx.ptr.clone(),
                    "this repository is also named by another connection with the same \
                     revisions (connections with different revisions are refused, §5.1.1): one \
                     repository",
                );
            }
            None => h.repos.push((r.path, r.url, r.refs, r.max_refs)),
        }
        h.id.clone()
    }
}

fn policy(id: &str, repos: &[(PGlob, String, Vec<PGlob>, Option<usize>)]) -> PolicyDoc {
    let policy = repos
        .iter()
        .enumerate()
        .map(|(i, (path, _, refs, max_refs))| {
            glob::policy_spec(
                format!("sb-repo-{}", i + 1),
                id,
                std::slice::from_ref(path),
                &[],
                Flags {
                    forks: true,
                    archived: true,
                    ignore_case: false,
                    skip_repo: false,
                    // The source's 64-revision cut, as `revisions` decided.
                    max_refs: *max_refs,
                },
                refs,
            )
        })
        .collect();
    glob::policy_doc(policy)
}

/// Emit the plain-git hosts.
pub(crate) fn finish(st: &mut State) {
    for h in std::mem::take(&mut st.git.hosts) {
        let doc = policy(&h.id, &h.repos);
        if PolicySet::compile(&doc).is_err() {
            st.items.push(Item {
                conn: None,
                pointer: String::new(),
                class: super::Class::Refused,
                text: format!(
                    "internal: the generated branch policy of host {} did not compile; please \
                     report this",
                    h.id
                ),
            });
            continue;
        }
        let config = HostConfig {
            id: h.id.clone(),
            kind: "plain_git".into(),
            display: None,
            base_url: h.origin.clone(),
            ca_file: None,
            sync_identity: None,
            policy_file: None,
            webhooks: false,
            max_staleness_s: None,
            anonymous_public: None,
            ado: None,
            repos: h
                .repos
                .iter()
                .map(|(path, url, _, _)| PlainRepoConfig {
                    path: path.to_string(),
                    url: url.clone(),
                    default_branch: None,
                    visibility: RepoVisibilityConfig::Private,
                })
                .collect(),
            bbc: None,
            github: None,
            gitlab: None,
            // Fail closed (TM-G8, TM-G11): no git:// and no downgraded checks.
            allow_insecure_git_protocol: false,
            fsck_skip: Vec::new(),
        };
        // The repos passed their field checks at intake; a failure here
        // is an importer bug, and the host is refused, not written.
        let checked = out::check_host(config).and_then(|c| Ok((c, out::check_policy(doc)?)));
        let Ok((config, policy)) = checked else {
            st.items.push(Item {
                conn: None,
                pointer: String::new(),
                class: super::Class::Refused,
                text: format!(
                    "internal: host {} holds a value that cannot be written safely; please \
                     report this",
                    h.id
                ),
            });
            continue;
        };
        st.hosts.push(HostPlan {
            config,
            policy,
            secrets: Vec::new(),
            conns: h.conns,
        });
    }
}

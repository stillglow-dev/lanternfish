//! The plain-git adapter (design §2.3 notes, §17 slice 8).
//!
//! Inventory comes from configuration: each repo is a URL, and the URL is
//! its [`HostRepoId`] (plain git has no immutable id). There are no PRs,
//! no host subscriptions (pushes are announced by a server-side
//! `post-receive` hook posting to the receiver) and no permission API:
//! permissions come only from the explicit ACL API, so every repo stays
//! `perm_state = pending` (default-deny, S1) until a grant is made.

use serde::{Deserialize, Serialize};

use crate::caps::{HostCaps, HostKind, Transport};
use crate::cost::Cost;
use crate::cred::{CredentialRecord, CredentialReport};
use crate::error::HostError;
use crate::gitx::{GitOptions, check_url};
use crate::host::{
    BoxFut, CodeHost, Delivery, GitRemote, GroupSnapshot, Hint, Identity, Op, Page, PageToken,
    PrMeta, ReceiverTarget, RefAccess, SubHealth, SubScope, Subscription, UserCredHandle,
    Watermark,
};
use crate::model::{
    HostAccount, HostGroup, HostId, HostRepoId, PermSnapshot, RepoKey, RepoMeta, UnixMillis,
    Visibility,
};
use crate::store::{Store, StoreError};

/// The budget bucket every plain-git operation charges.
pub const BUCKET: &str = "git";

/// One configured repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainGitRepo {
    /// Display name (`<host>/<path>`).
    pub repo_id: String,
    pub url: String,
    /// Full ref name; `None` lets the remote's `HEAD` decide.
    #[serde(default)]
    pub default_branch: Option<String>,
    /// Plain git has no visibility API; anything not configured is private.
    #[serde(default = "private")]
    pub visibility: Visibility,
}

fn private() -> Visibility {
    Visibility::Private
}

/// A plain-git host.
#[derive(Debug, Clone)]
pub struct PlainGitHost {
    id: HostId,
    caps: HostCaps,
    repos: Vec<PlainGitRepo>,
    git: GitOptions,
}

fn ready<'a, T: Send + 'a>(v: T) -> BoxFut<'a, T> {
    Box::pin(std::future::ready(v))
}

fn no_api<T>(what: &str) -> Result<T, HostError> {
    Err(HostError::Protocol {
        detail: format!("plain git has no {what} API; use the explicit ACL API"),
    })
}

impl PlainGitHost {
    /// Validates every URL up front (https/git only, no userinfo).
    pub fn new(id: HostId, repos: Vec<PlainGitRepo>, git: GitOptions) -> Result<Self, HostError> {
        let mut seen = std::collections::BTreeSet::new();
        for r in &repos {
            check_url(&r.url, &git)?;
            HostRepoId::new(r.url.clone()).map_err(|e| HostError::Protocol {
                detail: e.to_string(),
            })?;
            if !seen.insert(r.url.as_str()) {
                return Err(HostError::Protocol {
                    detail: format!("repo URL configured twice: {}", r.url),
                });
            }
            if let Some(b) = &r.default_branch
                && !(b.starts_with("refs/heads/") && crate::model::valid_ref_name(b))
            {
                return Err(HostError::Protocol {
                    detail: format!("default_branch {b:?} is not a refs/heads/ name"),
                });
            }
        }
        Ok(Self {
            id,
            caps: HostCaps::defaults(HostKind::PlainGit),
            repos,
            git,
        })
    }

    fn meta(&self, r: &PlainGitRepo) -> RepoMeta {
        RepoMeta {
            key: RepoKey::new(
                self.id.clone(),
                HostRepoId::new(r.url.clone()).expect("validated"),
            ),
            repo_id: r.repo_id.clone(),
            clone_url: r.url.clone(),
            default_branch: r.default_branch.clone(),
            visibility: r.visibility,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        }
    }

    pub fn metas(&self) -> Vec<RepoMeta> {
        self.repos.iter().map(|r| self.meta(r)).collect()
    }
}

/// Upsert the configured inventory into the store. New repos arrive
/// `perm_state = pending` (S1). A configured `default_branch: None` keeps
/// whatever the reconciler learned from the remote's `HEAD`.
pub fn sync_inventory(
    store: &mut Store,
    host: &PlainGitHost,
    now: UnixMillis,
) -> Result<Vec<RepoKey>, StoreError> {
    let mut discovered = Vec::new();
    for mut m in host.metas() {
        if m.default_branch.is_none()
            && let Some(rec) = store.repo(&m.key)?
        {
            m.default_branch = rec.default_branch;
        }
        if store.upsert_repo(&m, now)?.discovered {
            discovered.push(m.key.clone());
        }
    }
    Ok(discovered)
}

#[derive(Deserialize)]
struct HookBody {
    repo: String,
}

impl CodeHost for PlainGitHost {
    fn id(&self) -> &HostId {
        &self.id
    }
    fn caps(&self) -> &HostCaps {
        &self.caps
    }
    fn cost(&self, _op: &Op) -> Cost {
        Cost::one(BUCKET, 1.0)
    }
    fn head_is_authoritative(&self, repo: &RepoMeta) -> bool {
        // A configured default branch wins over the remote's HEAD.
        self.repos
            .iter()
            .find(|r| r.url == repo.key.repo.as_str())
            .is_some_and(|r| r.default_branch.is_none())
    }
    fn list_repos<'a>(
        &'a self,
        _id: &'a Identity,
        _page: Option<PageToken>,
    ) -> BoxFut<'a, Result<Page<RepoMeta>, HostError>> {
        ready(Ok(Page {
            items: self.metas(),
            next: None,
        }))
    }
    fn get_repo<'a>(
        &'a self,
        _id: &'a Identity,
        key: &'a HostRepoId,
    ) -> BoxFut<'a, Result<RepoMeta, HostError>> {
        let r = self
            .repos
            .iter()
            .find(|r| r.url == key.as_str())
            .map(|r| self.meta(r))
            .ok_or_else(|| HostError::ResourceGone {
                resource: crate::error::ResourceRef::Repo {
                    repo: RepoKey::new(self.id.clone(), key.clone()),
                },
                confirmed: false,
            });
        ready(r)
    }
    fn list_prs<'a>(
        &'a self,
        _id: &'a Identity,
        _repo: &'a HostRepoId,
        _since: Option<Watermark>,
    ) -> BoxFut<'a, Result<Page<PrMeta>, HostError>> {
        ready(Ok(Page {
            items: vec![],
            next: None,
        }))
    }
    fn git_remote(&self, repo: &RepoMeta, _id: &Identity) -> Result<GitRemote, HostError> {
        check_url(&repo.clone_url, &self.git)?;
        let transport = if repo.clone_url.starts_with("git://") {
            Transport::Git
        } else {
            Transport::Https
        };
        Ok(GitRemote {
            url: repo.clone_url.clone(),
            transport,
        })
    }
    fn subscribe<'a>(
        &'a self,
        _id: &'a Identity,
        _scope: &'a SubScope,
        _target: &'a ReceiverTarget,
    ) -> BoxFut<'a, Result<Subscription, HostError>> {
        ready(Err(HostError::Protocol {
            detail: "plain git subscriptions are server-side hooks installed by the operator"
                .into(),
        }))
    }
    fn subscription_health<'a>(
        &'a self,
        _id: &'a Identity,
        _sub: &'a Subscription,
    ) -> BoxFut<'a, Result<SubHealth, HostError>> {
        ready(Ok(SubHealth::Unmanaged))
    }
    /// A `post-receive` hook posts `{"repo": "<configured url>"}`. Only
    /// configured repos produce hints; anything else is ignored.
    fn parse_hint(&self, delivery: &Delivery) -> Vec<Hint> {
        if delivery.truncated {
            return vec![Hint::Unparsed {
                subscription: delivery.subscription.clone(),
            }];
        }
        match serde_json::from_slice::<HookBody>(&delivery.body_prefix) {
            Ok(b) => self
                .repos
                .iter()
                .filter(|r| r.url == b.repo)
                .filter_map(|r| HostRepoId::new(r.url.clone()).ok())
                .map(|repo| Hint::Refs { repo })
                .collect(),
            Err(_) => vec![Hint::Unparsed {
                subscription: delivery.subscription.clone(),
            }],
        }
    }
    fn sync_perms_repo<'a>(
        &'a self,
        _id: &'a Identity,
        _repo: &'a HostRepoId,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
        ready(no_api("permission"))
    }
    fn sync_perms_user<'a>(
        &'a self,
        _user: &'a UserCredHandle,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
        ready(no_api("permission"))
    }
    fn expand_group<'a>(
        &'a self,
        _id: &'a Identity,
        _g: &'a HostGroup,
    ) -> BoxFut<'a, Result<GroupSnapshot, HostError>> {
        ready(no_api("group"))
    }
    fn check_ref_access<'a>(
        &'a self,
        _id: &'a Identity,
        _acct: &'a HostAccount,
        _repo: &'a HostRepoId,
        _r: &'a str,
    ) -> BoxFut<'a, Result<RefAccess, HostError>> {
        ready(no_api("ref access"))
    }
    fn validate_credential<'a>(
        &'a self,
        _cred: &'a CredentialRecord,
    ) -> BoxFut<'a, Result<CredentialReport, HostError>> {
        ready(Ok(CredentialReport {
            accepted: true,
            warnings: vec!["plain git: the credential is only checked by the first fetch".into()],
            rejections: vec![],
            expires_at: None,
            scope_full: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::testing::now_or_never;
    use crate::model::IdentityId;
    use crate::store::{HostRecord, PermState};

    fn host(repos: Vec<PlainGitRepo>) -> Result<PlainGitHost, HostError> {
        let mut git = GitOptions::new("/nonexistent");
        git.allow_git_protocol = true;
        PlainGitHost::new(HostId::new("plain").unwrap(), repos, git)
    }

    fn repo(url: &str) -> PlainGitRepo {
        PlainGitRepo {
            repo_id: format!("plain/{}", url.rsplit('/').next().unwrap()),
            url: url.into(),
            default_branch: None,
            visibility: Visibility::Private,
        }
    }

    #[test]
    fn config_is_validated() {
        assert!(host(vec![repo("https://git.example.test/a.git")]).is_ok());
        assert!(host(vec![repo("https://u:p@git.example.test/a.git")]).is_err());
        assert!(host(vec![repo("file:///tmp/a.git")]).is_err());
        assert!(host(vec![repo("ssh://git.example.test/a.git")]).is_err());
        // TM-G11: without the host's opt-in, git:// is refused at config.
        assert!(
            PlainGitHost::new(
                HostId::new("plain").unwrap(),
                vec![repo("git://git.example.test/b.git")],
                GitOptions::new("/nonexistent"),
            )
            .is_err()
        );
        assert!(
            host(vec![
                repo("https://git.example.test/a.git"),
                repo("https://git.example.test/a.git")
            ])
            .is_err()
        );
        let mut r = repo("https://git.example.test/a.git");
        r.default_branch = Some("main".into());
        assert!(host(vec![r]).is_err());
    }

    #[test]
    fn inventory_is_default_deny_and_hints_only_known_repos() {
        let h = host(vec![
            repo("https://git.example.test/a.git"),
            repo("git://git.example.test/b.git"),
        ])
        .unwrap();
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(&d.path().join("s.sqlite")).unwrap();
        s.upsert_host(
            &HostRecord {
                id: h.id().clone(),
                base_url: String::new(),
                caps: h.caps().clone(),
                guard_mode: crate::guard::GuardMode::FailClosed,
            },
            UnixMillis(1),
        )
        .unwrap();
        let got = sync_inventory(&mut s, &h, UnixMillis(1)).unwrap();
        assert_eq!(got.len(), 2);
        for k in &got {
            assert_eq!(s.repo(k).unwrap().unwrap().perm_state, PermState::Pending);
        }
        assert!(
            sync_inventory(&mut s, &h, UnixMillis(2))
                .unwrap()
                .is_empty()
        );
        let id = Identity {
            id: IdentityId("sync".into()),
            host: h.id().clone(),
        };
        let page = now_or_never(h.list_repos(&id, None)).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(
            h.git_remote(&page.items[1], &id).unwrap().transport,
            Transport::Git
        );
        assert!(now_or_never(h.sync_perms_repo(&id, &page.items[0].key.repo)).is_err());
        let hint = |body: &str| {
            h.parse_hint(&Delivery {
                subscription: "s".into(),
                headers: vec![],
                body_prefix: body.as_bytes().to_vec(),
                truncated: false,
            })
        };
        assert_eq!(
            hint(r#"{"repo":"https://git.example.test/a.git"}"#),
            vec![Hint::Refs {
                repo: page.items[0].key.repo.clone()
            }]
        );
        assert!(hint(r#"{"repo":"https://evil.example.test/x.git"}"#).is_empty());
        assert!(matches!(hint("not json")[0], Hint::Unparsed { .. }));
    }
}

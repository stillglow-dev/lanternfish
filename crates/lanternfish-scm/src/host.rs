//! The `CodeHost` trait (design §2.3).
//!
//! Decision taken at slice 1 (design left it open): async methods return a
//! boxed `Send` future ([`BoxFut`]) instead of native `async fn`, so the
//! trait stays dyn-compatible and the reconciler and permission engine can
//! hold a mixed fleet as `Arc<dyn CodeHost>`. No `async-trait` dependency is
//! needed. A compile test below builds `Arc<dyn CodeHost>`.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

use crate::caps::{HostCaps, Transport};
use crate::cost::Cost;
use crate::cred::{CredentialRecord, CredentialReport};
use crate::error::HostError;
use crate::model::{
    HostAccount, HostGroup, HostId, HostRepoId, IdentityId, PermSnapshot, RepoKey, RepoMeta,
    UnixMillis,
};

/// A boxed, `Send` future: the return type of every async trait method.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An identity to act as (a sync identity, usually).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Identity {
    pub id: IdentityId,
    pub host: HostId,
}

/// A handle to a user's delegated credential or impersonation target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UserCredHandle {
    pub identity: IdentityId,
    pub account: HostAccount,
}

/// Opaque continuation token for paged listings; persisted so a restart
/// resumes where it stopped (design §6.5).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageToken(pub String);

/// A page of results. `complete` is true only on the last page of an
/// uninterrupted sequence (needed to confirm a gone repo, §3.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<PageToken>,
}

/// An incremental-listing watermark (updated_at, etag, or host cursor).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watermark(pub String);

/// An open PR/MR whose source branch lives in the same repo (design §10.2
/// step 4). Never a PR ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrMeta {
    pub id: String,
    pub source_ref: String,
    pub same_repo: bool,
    pub updated_at: Option<UnixMillis>,
}

/// How to reach the repo over git. The URL never carries userinfo (S7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRemote {
    pub url: String,
    pub transport: Transport,
}

/// Scope of a subscription.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum SubScope {
    System,
    Group(String),
    Workspace(String),
    Project(String),
    Repo(HostRepoId),
}

/// Where the host should deliver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiverTarget {
    pub url: String,
    /// The HMAC secret the host signs deliveries with, where the host's
    /// scheme has one. Only the handle is held; adapters resolve it when
    /// they register the hook.
    #[serde(default)]
    pub secret: Option<crate::cred::SecretRef>,
}

/// A registered subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub id: String,
    pub host: HostId,
    pub host_sub_id: Option<String>,
    pub scope: SubScope,
    /// The receiver URL the hook was registered with (health compares it).
    #[serde(default)]
    pub target_url: Option<String>,
}

/// Subscription states (design §9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum SubHealth {
    Healthy,
    Degraded(String),
    Disabled { by_host: bool },
    Missing,
    Unmanaged,
    Unsupported,
}

impl SubHealth {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded(_) => "degraded",
            Self::Disabled { .. } => "disabled",
            Self::Missing => "missing",
            Self::Unmanaged => "unmanaged",
            Self::Unsupported => "unsupported",
        }
    }
}

/// A received webhook delivery, already MAC-verified and size-bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub subscription: String,
    pub headers: Vec<(String, String)>,
    /// At most `max_body` bytes of the body (§8).
    pub body_prefix: Vec<u8>,
    pub truncated: bool,
}

/// What a delivery means. Never carries tips (S2).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Hint {
    Refs {
        repo: HostRepoId,
    },
    RepoLifecycle {
        repo: HostRepoId,
    },
    Membership {
        subject: String,
    },
    /// The repo's ACL changed (Gerrit `refs/meta/config`): expire its probe
    /// answers and derive its structure again (design §19.7).
    Acl {
        repo: HostRepoId,
    },
    /// Every ACL answer on the host may have changed (All-Projects config,
    /// a group edit): expire every cached probe.
    AclHost,
    /// Verified but unparseable: every repo the subscription covers.
    Unparsed {
        subscription: String,
    },
}

/// Members of one host group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSnapshot {
    pub group: HostGroup,
    pub members: Vec<String>,
    pub as_of: UnixMillis,
    pub complete: bool,
}

/// Result of a ref-level probe (Gerrit `check.access`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefAccess {
    Allowed,
    Denied,
}

/// Operations a host charges for (the cost model's input).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    ListRepos,
    GetRepo,
    ListPrs,
    Advertise,
    Fetch,
    Subscribe,
    SubscriptionHealth,
    SyncPermsRepo,
    SyncPermsUser,
    ExpandGroup,
    CheckRefAccess,
    ValidateCredential,
}

/// Throttle signals an adapter saw (429, or a delayed 200 with
/// `Retry-After`) that the budget holder has not applied yet. Adapters do
/// not hold the budget, so they record here and the sync loop drains the
/// signals into `Budget::throttle` (design §5.1, §7).
#[derive(Debug, Default)]
pub struct ThrottleSignals(
    std::sync::Mutex<Vec<(crate::error::BucketId, Option<std::time::Duration>)>>,
);

impl ThrottleSignals {
    pub fn record(&self, bucket: crate::error::BucketId, retry_after: Option<std::time::Duration>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((bucket, retry_after));
    }

    pub fn drain(&self) -> Vec<(crate::error::BucketId, Option<std::time::Duration>)> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// One code host. Every method that talks to the host charges the cost
/// model through [`CodeHost::cost`] before it is issued (S8; enforced by the
/// caller, which holds the budget).
pub trait CodeHost: Send + Sync {
    fn id(&self) -> &HostId;
    fn caps(&self) -> &HostCaps;
    fn cost(&self, op: &Op) -> Cost;
    /// Whether the remote's `HEAD` symref is the source of truth for this
    /// repo's default branch. When false (the default), inventory owns the
    /// default branch and the reconciler only fills one that is unknown,
    /// so the two never undo each other. Plain git with no configured
    /// default follows `HEAD`.
    fn head_is_authoritative(&self, _repo: &RepoMeta) -> bool {
        false
    }
    /// Whether the reconciler must leave this repo alone for now and keep
    /// its last tips (BBDC repos that are OFFLINE or INITIALISING: an empty
    /// advertisement there would read as "every ref deleted").
    fn skip_reconcile(&self, _repo: &RepoMeta) -> bool {
        false
    }
    /// Why [`CodeHost::skip_reconcile`] skips `repo`, when the store does
    /// not already record it (`disabled` and an empty clone URL are
    /// recorded): the reconciler persists it as a sync hold (D37), so the
    /// serve role can tell readers the content is frozen.
    fn skip_cause(&self, _repo: &RepoMeta) -> Option<crate::store::SyncHoldCause> {
        None
    }
    /// Throttle signals seen since the last call (see [`ThrottleSignals`]).
    fn drain_throttle(&self) -> Vec<(crate::error::BucketId, Option<std::time::Duration>)> {
        Vec::new()
    }

    // Inventory
    fn list_repos<'a>(
        &'a self,
        id: &'a Identity,
        page: Option<PageToken>,
    ) -> BoxFut<'a, Result<Page<RepoMeta>, HostError>>;
    fn get_repo<'a>(
        &'a self,
        id: &'a Identity,
        key: &'a HostRepoId,
    ) -> BoxFut<'a, Result<RepoMeta, HostError>>;
    /// REST metadata about open PRs. Tips for the reconciler come from
    /// `ls-remote`, never from here.
    fn list_prs<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
        since: Option<Watermark>,
    ) -> BoxFut<'a, Result<Page<PrMeta>, HostError>>;
    fn git_remote(&self, repo: &RepoMeta, id: &Identity) -> Result<GitRemote, HostError>;
    /// The git credential for this repo right now, where the host's
    /// credential is per repo or expires (GitHub App installation tokens,
    /// `scm-github.md` §5.5, OD1). `Ok(None)`, the default: use the
    /// loop's static credential. The reconciler asks once per attempt and
    /// uses the answer for both the advertisement and the fetch. Must not
    /// touch the network (it is synchronous).
    fn git_cred_for(
        &self,
        _repo: &RepoMeta,
        _id: &Identity,
    ) -> Result<Option<crate::gitx::GitCred>, HostError> {
        Ok(None)
    }

    // Events
    fn subscribe<'a>(
        &'a self,
        id: &'a Identity,
        scope: &'a SubScope,
        target: &'a ReceiverTarget,
    ) -> BoxFut<'a, Result<Subscription, HostError>>;
    fn subscription_health<'a>(
        &'a self,
        id: &'a Identity,
        sub: &'a Subscription,
    ) -> BoxFut<'a, Result<SubHealth, HostError>>;
    /// Parse a delivery into hints. Pure: no network, no store.
    fn parse_hint(&self, delivery: &Delivery) -> Vec<Hint>;

    // Permissions
    fn sync_perms_repo<'a>(
        &'a self,
        id: &'a Identity,
        repo: &'a HostRepoId,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>>;
    fn sync_perms_user<'a>(
        &'a self,
        user: &'a UserCredHandle,
    ) -> BoxFut<'a, Result<PermSnapshot, HostError>>;
    fn expand_group<'a>(
        &'a self,
        id: &'a Identity,
        g: &'a HostGroup,
    ) -> BoxFut<'a, Result<GroupSnapshot, HostError>>;
    /// Only on hosts with `ref_read_acl`.
    fn check_ref_access<'a>(
        &'a self,
        id: &'a Identity,
        acct: &'a HostAccount,
        repo: &'a HostRepoId,
        r: &'a str,
    ) -> BoxFut<'a, Result<RefAccess, HostError>>;

    // Credentials
    fn validate_credential<'a>(
        &'a self,
        cred: &'a CredentialRecord,
    ) -> BoxFut<'a, Result<CredentialReport, HostError>>;
}

/// The repo key for a host repo id on `host`.
pub fn repo_key(host: &dyn CodeHost, repo: HostRepoId) -> RepoKey {
    RepoKey::new(host.id().clone(), repo)
}

#[cfg(test)]
pub(crate) mod testing {
    //! A scripted fake host and a no-runtime executor for ready futures.
    use super::*;
    use crate::caps::HostKind;
    use crate::model::{Granularity, Visibility};
    use std::task::{Context, Poll, Waker};

    /// Poll a future that is expected to be ready immediately.
    pub fn now_or_never<F: Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("fake host future was not ready"),
        }
    }

    #[derive(Debug)]
    pub struct FakeHost {
        pub id: HostId,
        pub caps: HostCaps,
        pub repos: Vec<RepoMeta>,
    }

    impl FakeHost {
        pub fn new(n: usize) -> Self {
            let id = HostId::new("fake").unwrap();
            let repos = (0..n)
                .map(|i| RepoMeta {
                    key: RepoKey::new(id.clone(), HostRepoId::new(i.to_string()).unwrap()),
                    repo_id: format!("fake/r{i}"),
                    clone_url: format!("https://git.example.test/r{i}.git"),
                    default_branch: Some("refs/heads/main".into()),
                    visibility: Visibility::Private,
                    archived: false,
                    disabled: false,
                    fork_of: None,
                    repository_access_private: false,
                    guest_audience: Default::default(),
                    etag: None,
                    updated_at: None,
                })
                .collect();
            Self {
                id,
                caps: HostCaps::defaults(HostKind::PlainGit),
                repos,
            }
        }
    }

    fn ready<'a, T: Send + 'a>(v: T) -> BoxFut<'a, T> {
        Box::pin(std::future::ready(v))
    }

    impl CodeHost for FakeHost {
        fn id(&self) -> &HostId {
            &self.id
        }
        fn caps(&self) -> &HostCaps {
            &self.caps
        }
        fn cost(&self, _op: &Op) -> Cost {
            Cost::one("rest", 1.0)
        }
        fn list_repos<'a>(
            &'a self,
            _id: &'a Identity,
            page: Option<PageToken>,
        ) -> BoxFut<'a, Result<Page<RepoMeta>, HostError>> {
            let start: usize = page.and_then(|p| p.0.parse().ok()).unwrap_or(0);
            let end = (start + 2).min(self.repos.len());
            let next = (end < self.repos.len()).then(|| PageToken(end.to_string()));
            ready(Ok(Page {
                items: self.repos[start..end].to_vec(),
                next,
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
                .find(|r| &r.key.repo == key)
                .cloned()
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
            Ok(GitRemote {
                url: repo.clone_url.clone(),
                transport: Transport::Https,
            })
        }
        fn subscribe<'a>(
            &'a self,
            _id: &'a Identity,
            scope: &'a SubScope,
            _t: &'a ReceiverTarget,
        ) -> BoxFut<'a, Result<Subscription, HostError>> {
            ready(Ok(Subscription {
                id: "s1".into(),
                host: self.id.clone(),
                host_sub_id: None,
                scope: scope.clone(),
                target_url: None,
            }))
        }
        fn subscription_health<'a>(
            &'a self,
            _id: &'a Identity,
            _s: &'a Subscription,
        ) -> BoxFut<'a, Result<SubHealth, HostError>> {
            ready(Ok(SubHealth::Healthy))
        }
        fn parse_hint(&self, d: &Delivery) -> Vec<Hint> {
            vec![Hint::Unparsed {
                subscription: d.subscription.clone(),
            }]
        }
        fn sync_perms_repo<'a>(
            &'a self,
            id: &'a Identity,
            repo: &'a HostRepoId,
        ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
            ready(Ok(PermSnapshot {
                scope: crate::model::SnapshotScope::Repo {
                    repo: RepoKey::new(self.id.clone(), repo.clone()),
                },
                as_of: UnixMillis(1),
                granularity: Granularity::Repo,
                grants: vec![],
                visibility: Some(Visibility::Private),
                complete: true,
                lossy: vec![],
                identity: id.id.clone(),
            }))
        }
        fn sync_perms_user<'a>(
            &'a self,
            user: &'a UserCredHandle,
        ) -> BoxFut<'a, Result<PermSnapshot, HostError>> {
            ready(Ok(PermSnapshot {
                scope: crate::model::SnapshotScope::User {
                    account: user.account.clone(),
                },
                as_of: UnixMillis(1),
                granularity: Granularity::Repo,
                grants: vec![],
                visibility: None,
                complete: true,
                lossy: vec![],
                identity: user.identity.clone(),
            }))
        }
        fn expand_group<'a>(
            &'a self,
            _id: &'a Identity,
            g: &'a HostGroup,
        ) -> BoxFut<'a, Result<GroupSnapshot, HostError>> {
            ready(Ok(GroupSnapshot {
                group: g.clone(),
                members: vec![],
                as_of: UnixMillis(1),
                complete: true,
            }))
        }
        fn check_ref_access<'a>(
            &'a self,
            _i: &'a Identity,
            _a: &'a HostAccount,
            _r: &'a HostRepoId,
            _n: &'a str,
        ) -> BoxFut<'a, Result<RefAccess, HostError>> {
            ready(Ok(RefAccess::Denied))
        }
        fn validate_credential<'a>(
            &'a self,
            _c: &'a CredentialRecord,
        ) -> BoxFut<'a, Result<CredentialReport, HostError>> {
            ready(Ok(CredentialReport {
                accepted: true,
                warnings: vec![],
                rejections: vec![],
                expires_at: None,
                scope_full: None,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{FakeHost, now_or_never};
    use super::*;
    use std::sync::Arc;

    #[test]
    fn code_host_is_dyn_compatible_and_pages() {
        let hosts: Vec<Arc<dyn CodeHost>> = vec![Arc::new(FakeHost::new(5))];
        let h = &hosts[0];
        let ident = Identity {
            id: IdentityId("sync".into()),
            host: h.id().clone(),
        };
        let mut page = None;
        let mut all = Vec::new();
        loop {
            let p = now_or_never(h.list_repos(&ident, page)).unwrap();
            all.extend(p.items);
            match p.next {
                Some(n) => page = Some(n),
                None => break,
            }
        }
        assert_eq!(all.len(), 5);
        let missing = HostRepoId::new("nope").unwrap();
        assert!(now_or_never(h.get_repo(&ident, &missing)).is_err());
        assert_eq!(
            repo_key(h.as_ref(), HostRepoId::new("1").unwrap()).encode(),
            "fake:1"
        );
    }

    fn assert_send<T: Send>(_: &T) {}

    #[test]
    fn futures_are_send() {
        let h = FakeHost::new(1);
        let ident = Identity {
            id: IdentityId("sync".into()),
            host: h.id().clone(),
        };
        let f = h.list_repos(&ident, None);
        assert_send(&f);
        drop(f);
    }
}

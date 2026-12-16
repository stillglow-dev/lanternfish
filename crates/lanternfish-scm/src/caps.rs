//! Per-host capability flags (design §2.2).
//!
//! [`HostCaps::defaults`] holds the research defaults (R§3.1). A probe may
//! only make a capability weaker than its default without operator
//! sign-off ([`HostCaps::apply_probe`]): a capability we wrongly believe in
//! (say, complete group expansion) could under-disclose a lossy snapshot,
//! while a capability we wrongly doubt only costs work.

use serde::{Deserialize, Serialize};

/// The kind of code host behind an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    PlainGit,
    Bbdc,
    Gerrit,
    GitLab,
    AdoServices,
    AdoServer,
    Bbc,
    Gitea,
    Forgejo,
    /// GitHub.com organisations and GitHub Enterprise Server (one kind; the
    /// deployment is configuration, design `scm-github.md` §4.1). Pinned
    /// to `"github"`: `snake_case` would make it `git_hub`.
    #[serde(rename = "github")]
    GitHub,
}

impl HostKind {
    pub const ALL: [HostKind; 10] = [
        Self::PlainGit,
        Self::Bbdc,
        Self::Gerrit,
        Self::GitLab,
        Self::AdoServices,
        Self::AdoServer,
        Self::Bbc,
        Self::Gitea,
        Self::Forgejo,
        Self::GitHub,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PlainGit => "plain_git",
            Self::Bbdc => "bbdc",
            Self::Gerrit => "gerrit",
            Self::GitLab => "gitlab",
            Self::AdoServices => "ado_services",
            Self::AdoServer => "ado_server",
            Self::Bbc => "bbc",
            Self::Gitea => "gitea",
            Self::Forgejo => "forgejo",
            Self::GitHub => "github",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// Which permission changes the host announces. Ordered weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermEvents {
    None,
    Membership,
    Full,
}

/// Which repo lifecycle events arrive as hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct LifecycleEvents {
    pub create: bool,
    pub delete: bool,
    pub rename: bool,
    pub transfer: bool,
    pub visibility: bool,
    pub archive: bool,
}

impl LifecycleEvents {
    fn no_stronger_than(&self, d: &Self) -> bool {
        (!self.create || d.create)
            && (!self.delete || d.delete)
            && (!self.rename || d.rename)
            && (!self.transfer || d.transfer)
            && (!self.visibility || d.visibility)
            && (!self.archive || d.archive)
    }
}

/// Webhook scopes the host offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookKind {
    System,
    Group,
    Workspace,
    Project,
    Repo,
    StreamEvents,
    ServerHook,
}

/// How deliveries are authenticated.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SigScheme {
    HmacSha256 {
        header: String,
    },
    SharedSecretHeader {
        header: String,
    },
    BasicAuth,
    /// The Standard Webhooks scheme (GitLab ≥ 19.1, design scm-gitlab.md
    /// F23): `webhook-id`, `webhook-timestamp` and `webhook-signature`
    /// headers; HMAC-SHA256 over `id.timestamp.body` with a base64 key, the
    /// signature base64 in `v1,<sig>` values. Not a raw-body HMAC.
    StandardWebhooks,
    /// No signature: accepted only from configured source CIDRs (§8).
    None,
}

/// User-centric permission mode. Ordered weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserCentric {
    None,
    DelegatedToken,
    Impersonate,
}

/// Repo-centric permission mode. Ordered weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoCentric {
    None,
    SelfEvaluated,
    ExplicitOnly,
    Effective,
}

/// Group expansion completeness. Ordered weakest first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GroupExpansion {
    None,
    Lossy { reason: String },
    Complete,
}

impl GroupExpansion {
    fn rank(&self) -> u8 {
        match self {
            Self::None => 0,
            Self::Lossy { .. } => 1,
            Self::Complete => 2,
        }
    }
}

/// Whether a push payload's tips may be used. Always `Never` (S2); the type
/// exists so that no adapter can claim otherwise without a visible change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    Never,
}

/// Git transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Https,
    Ssh,
    Git,
}

/// Capabilities of one host (design §2.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCaps {
    pub kind: HostKind,
    pub version: Option<String>,
    pub ref_read_acl: bool,
    pub perm_events: PermEvents,
    pub lifecycle_events: LifecycleEvents,
    pub webhook_kinds: Vec<WebhookKind>,
    pub webhook_signature: SigScheme,
    pub user_centric_mode: UserCentric,
    pub repo_centric_perms: RepoCentric,
    pub group_expansion: GroupExpansion,
    pub push_payload_trust: Trust,
    pub git_transport: Vec<Transport>,
    pub default_concurrency: u32,
}

/// A probe result that would strengthen a capability past its default.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "probe for {kind:?} claims stronger {field} than the research default; needs operator sign-off"
)]
pub struct StrongerThanDefault {
    pub kind: HostKind,
    pub field: &'static str,
}

impl HostCaps {
    /// Research defaults (design §2.2 table, R§3.1).
    pub fn defaults(kind: HostKind) -> Self {
        use GroupExpansion as G;
        let hmac = |h: &str| SigScheme::HmacSha256 {
            header: h.to_string(),
        };
        let lossy = |r: &str| G::Lossy {
            reason: r.to_string(),
        };
        let (ref_read_acl, perm_events, kinds, sig, user, repo, group, conc) = match kind {
            HostKind::PlainGit => (
                false,
                PermEvents::None,
                vec![WebhookKind::ServerHook],
                hmac("X-Lanternfish-Signature"),
                UserCentric::None,
                RepoCentric::ExplicitOnly,
                G::None,
                8,
            ),
            HostKind::Bbdc => (
                false,
                PermEvents::None,
                vec![WebhookKind::Project, WebhookKind::Repo],
                hmac("X-Hub-Signature"),
                UserCentric::DelegatedToken,
                RepoCentric::Effective,
                lossy("nesting_undocumented"),
                4,
            ),
            HostKind::Gerrit => (
                true,
                PermEvents::None,
                vec![WebhookKind::StreamEvents],
                SigScheme::None,
                UserCentric::Impersonate,
                RepoCentric::SelfEvaluated,
                lossy("external_subgroup_dropped"),
                2,
            ),
            HostKind::GitLab => (
                false,
                PermEvents::Membership,
                vec![
                    WebhookKind::System,
                    WebhookKind::Group,
                    WebhookKind::Project,
                ],
                SigScheme::StandardWebhooks,
                UserCentric::Impersonate,
                RepoCentric::Effective,
                G::Complete,
                4,
            ),
            HostKind::AdoServices => (
                false,
                PermEvents::None,
                vec![WebhookKind::Project],
                SigScheme::BasicAuth,
                UserCentric::DelegatedToken,
                RepoCentric::Effective,
                lossy("graph_depth_1"),
                4,
            ),
            HostKind::AdoServer => (
                false,
                PermEvents::None,
                vec![WebhookKind::Project],
                SigScheme::BasicAuth,
                UserCentric::None,
                RepoCentric::Effective,
                lossy("unverified_server_expansion"),
                4,
            ),
            HostKind::Bbc => (
                false,
                PermEvents::None,
                vec![WebhookKind::Workspace, WebhookKind::Repo],
                hmac("X-Hub-Signature"),
                UserCentric::DelegatedToken,
                RepoCentric::Effective,
                G::Complete,
                4,
            ),
            HostKind::Gitea | HostKind::Forgejo => (
                false,
                PermEvents::None,
                vec![WebhookKind::Group, WebhookKind::Repo],
                hmac(if kind == HostKind::Gitea {
                    "X-Gitea-Signature"
                } else {
                    "X-Forgejo-Signature"
                }),
                UserCentric::Impersonate,
                RepoCentric::Effective,
                G::Complete,
                4,
            ),
            // `scm-github.md` §11: membership events are hints only (F62);
            // organisation and repository hooks signed with
            // `X-Hub-Signature-256` (F58); delegated user tokens; the
            // collaborator listing is effective (teams, nested teams,
            // owners, base permission folded in, F26), so no group subject
            // is ever emitted.
            HostKind::GitHub => (
                false,
                PermEvents::Membership,
                vec![WebhookKind::Group, WebhookKind::Repo],
                hmac("X-Hub-Signature-256"),
                UserCentric::DelegatedToken,
                RepoCentric::Effective,
                G::Complete,
                4,
            ),
        };
        let lifecycle = match kind {
            HostKind::GitLab => LifecycleEvents {
                create: true,
                delete: true,
                rename: true,
                transfer: true,
                visibility: false,
                archive: false,
            },
            HostKind::Gitea | HostKind::Forgejo => LifecycleEvents {
                create: true,
                delete: true,
                ..Default::default()
            },
            // Workspace hooks: `repo:created`, `repo:deleted`,
            // `repo:updated`, `repo:transfer` (design §21.9). Hints only;
            // no privacy-flip or archive event exists [BC7].
            HostKind::Bbc => LifecycleEvents {
                create: true,
                delete: true,
                rename: true,
                transfer: true,
                visibility: false,
                archive: false,
            },
            // `repository` events: created, deleted, renamed, transferred,
            // privatized/publicized, archived/unarchived (F61). Hints only.
            HostKind::GitHub => LifecycleEvents {
                create: true,
                delete: true,
                rename: true,
                transfer: true,
                visibility: true,
                archive: true,
            },
            _ => LifecycleEvents::default(),
        };
        let transport = match kind {
            HostKind::PlainGit => vec![Transport::Https, Transport::Git],
            _ => vec![Transport::Https],
        };
        Self {
            kind,
            version: None,
            ref_read_acl,
            perm_events,
            lifecycle_events: lifecycle,
            webhook_kinds: kinds,
            webhook_signature: sig,
            user_centric_mode: user,
            repo_centric_perms: repo,
            group_expansion: group,
            push_payload_trust: Trust::Never,
            git_transport: transport,
            default_concurrency: conc,
        }
    }

    /// Merge a probe result: accepted only if no field is stronger than the
    /// research default for this kind. `version`, transports and
    /// concurrency are operational facts and are taken as probed (the
    /// concurrency only downward).
    pub fn apply_probe(kind: HostKind, probed: HostCaps) -> Result<HostCaps, StrongerThanDefault> {
        let d = Self::defaults(kind);
        let err = |field| Err(StrongerThanDefault { kind, field });
        if probed.kind != kind {
            return err("kind");
        }
        if probed.ref_read_acl && !d.ref_read_acl {
            return err("ref_read_acl");
        }
        if probed.perm_events > d.perm_events {
            return err("perm_events");
        }
        if !probed
            .lifecycle_events
            .no_stronger_than(&d.lifecycle_events)
        {
            return err("lifecycle_events");
        }
        if probed
            .webhook_kinds
            .iter()
            .any(|k| !d.webhook_kinds.contains(k))
        {
            return err("webhook_kinds");
        }
        if probed.user_centric_mode > d.user_centric_mode {
            return err("user_centric_mode");
        }
        if probed.repo_centric_perms > d.repo_centric_perms {
            return err("repo_centric_perms");
        }
        if probed.group_expansion.rank() > d.group_expansion.rank() {
            return err("group_expansion");
        }
        if probed.default_concurrency > d.default_concurrency {
            return err("default_concurrency");
        }
        Ok(probed)
    }

    /// Ref-level ACL units exist only where the host enforces read per ref.
    pub fn ref_level_units(&self) -> bool {
        self.ref_read_acl
    }

    /// True when a repo-centric snapshot from this host may be lossy and
    /// must therefore be completed user-centrically or disclosed (§4.2).
    pub fn expansion_may_be_lossy(&self) -> bool {
        !matches!(self.group_expansion, GroupExpansion::Complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_never_trust_payloads_and_only_gerrit_has_ref_acl() {
        for k in HostKind::ALL {
            let c = HostCaps::defaults(k);
            assert_eq!(c.push_payload_trust, Trust::Never);
            assert_eq!(c.ref_read_acl, k == HostKind::Gerrit, "{k:?}");
            assert!(c.default_concurrency >= 1);
            assert_eq!(HostKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(HostCaps::defaults(HostKind::Gerrit).default_concurrency, 2);
        assert_eq!(
            HostCaps::defaults(HostKind::GitLab).perm_events,
            PermEvents::Membership
        );
        assert!(HostCaps::defaults(HostKind::Bbdc).expansion_may_be_lossy());
        // GitLab signs with Standard Webhooks, never a raw-body HMAC (F23).
        assert_eq!(
            HostCaps::defaults(HostKind::GitLab).webhook_signature,
            SigScheme::StandardWebhooks
        );
        for k in HostKind::ALL {
            if k != HostKind::GitLab {
                assert_ne!(
                    HostCaps::defaults(k).webhook_signature,
                    SigScheme::StandardWebhooks,
                    "{k:?}"
                );
            }
        }
        assert!(!HostCaps::defaults(HostKind::GitLab).expansion_may_be_lossy());
    }

    /// `scm-github.md` §11, and the stable names the store and config use.
    #[test]
    fn github_defaults_and_names() {
        let c = HostCaps::defaults(HostKind::GitHub);
        assert_eq!(HostKind::ALL.len(), 10);
        assert_eq!(HostKind::parse("github"), Some(HostKind::GitHub));
        assert_eq!(
            serde_json::to_string(&HostKind::GitHub).unwrap(),
            "\"github\""
        );
        assert_eq!(
            serde_json::from_str::<HostKind>("\"github\"").unwrap(),
            HostKind::GitHub
        );
        assert!(!c.ref_read_acl);
        assert_eq!(c.perm_events, PermEvents::Membership);
        assert_eq!(
            c.lifecycle_events,
            LifecycleEvents {
                create: true,
                delete: true,
                rename: true,
                transfer: true,
                visibility: true,
                archive: true,
            }
        );
        assert_eq!(c.webhook_kinds, vec![WebhookKind::Group, WebhookKind::Repo]);
        assert_eq!(
            c.webhook_signature,
            SigScheme::HmacSha256 {
                header: "X-Hub-Signature-256".into()
            }
        );
        assert_eq!(c.user_centric_mode, UserCentric::DelegatedToken);
        assert_eq!(c.repo_centric_perms, RepoCentric::Effective);
        assert_eq!(c.group_expansion, GroupExpansion::Complete);
        assert_eq!(c.git_transport, vec![Transport::Https]);
        assert_eq!(c.default_concurrency, 4);
    }

    #[test]
    fn probe_may_weaken_but_not_strengthen() {
        let mut weaker = HostCaps::defaults(HostKind::GitLab);
        weaker.perm_events = PermEvents::None;
        weaker.group_expansion = GroupExpansion::Lossy {
            reason: "probe".into(),
        };
        weaker.version = Some("19.2".into());
        assert!(HostCaps::apply_probe(HostKind::GitLab, weaker).is_ok());

        let mut stronger = HostCaps::defaults(HostKind::Bbdc);
        stronger.group_expansion = GroupExpansion::Complete;
        assert_eq!(
            HostCaps::apply_probe(HostKind::Bbdc, stronger)
                .unwrap_err()
                .field,
            "group_expansion"
        );

        let mut acl = HostCaps::defaults(HostKind::AdoServices);
        acl.ref_read_acl = true;
        assert_eq!(
            HostCaps::apply_probe(HostKind::AdoServices, acl)
                .unwrap_err()
                .field,
            "ref_read_acl"
        );

        let mut conc = HostCaps::defaults(HostKind::Gerrit);
        conc.default_concurrency = 16;
        assert!(HostCaps::apply_probe(HostKind::Gerrit, conc).is_err());

        let mut life = HostCaps::defaults(HostKind::Bbdc);
        life.lifecycle_events.visibility = true;
        assert!(HostCaps::apply_probe(HostKind::Bbdc, life).is_err());
    }
}

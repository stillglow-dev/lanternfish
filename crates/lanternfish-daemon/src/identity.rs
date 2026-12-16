//! Principal → host accounts (design `e2e.md` §5.2).
//!
//! Links always point at the host's **stable** account id. A configured
//! username is resolved once through an [`AccountResolver`] (the host
//! adapter, through the sync identity); the username itself is never
//! stored. [`apply`] makes the store's operator links and config grants
//! exactly what the config says, in one transaction each; a link or grant
//! that left the config is revoked at once (the epoch moves with it).

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use lanternfish_scm::caps::HostCaps;
use lanternfish_scm::caps::HostKind;
use lanternfish_scm::guard::GuardMode;
use lanternfish_scm::model::{AclUnit, HostId, HostRepoId, PrincipalId, RepoKey, UnixMillis};
use lanternfish_scm::store::{HostRecord, OperatorLink, Reconciled, Store};

use crate::config::{Config, LinkTarget};

/// Release the old subject's assertion during an IdP subject change.
pub fn remove_idp_link(cfg: &Config, principal: String, host: &str, account: &str) -> Result<bool> {
    use crate::config::{LogLevel, canonical_account_id};
    use crate::restore::{LockMode, lock_data_dir};

    cfg.auth
        .oidc
        .as_ref()
        .context("an OIDC configuration is required")?;
    anyhow::ensure!(
        crate::oidc::claims::valid_principal_id(&principal),
        "expected the old principal id with its OIDC prefix"
    );
    let kind = cfg
        .host(host)
        .and_then(|h| h.host_kind())
        .context("unknown link host")?;
    anyhow::ensure!(
        canonical_account_id(kind, account),
        "expected a stable account id for the host"
    );
    let host = HostId::new(host).map_err(|_| anyhow::anyhow!("invalid host id"))?;
    let _lock = lock_data_dir(&cfg.data_dir, LockMode::Shared)?;
    let path = cfg.store_path();
    // Refuse a missing, old or restore-marked store. The shared data-dir
    // lock keeps restore from replacing it between the check and the write.
    Store::open_read_only(&path)?;
    let removed = Store::open(&path)?.retire_idp_link(&PrincipalId(principal), &host, account)?;
    crate::log::event(
        LogLevel::Info,
        "perms",
        "operator_idp_link_removal",
        &[("retired", true.into()), ("removed", removed.into())],
    );
    Ok(removed)
}

/// Resolves a username on a host to that host's stable account id.
pub trait AccountResolver {
    fn resolve(&self, host: &HostId, username: &str) -> Result<String>;
}

/// The resolver of a build without host adapters wired: refuses every
/// username (fail closed; the operator can give `{ id = "..." }`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoResolver;

impl AccountResolver for NoResolver {
    fn resolve(&self, host: &HostId, _username: &str) -> Result<String> {
        bail!(
            "host {host}: username links need the host adapter, which this build does not run; \
             link by stable account id with {{ id = \"...\" }}"
        )
    }
}

/// The operator links the config asks for, resolved to stable ids.
pub fn desired_links(cfg: &Config, resolver: &dyn AccountResolver) -> Result<Vec<OperatorLink>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for p in &cfg.principals {
        for (host, target) in &p.links {
            let h = HostId::new(host.clone()).map_err(|e| anyhow::anyhow!("host {host:?}: {e}"))?;
            let account = match target {
                LinkTarget::Id { id } => id.clone(),
                LinkTarget::Username(u) => resolver
                    .resolve(&h, u)
                    .with_context(|| format!("principal {}: link on {host}", p.id))?,
            };
            if account.is_empty() {
                bail!("principal {}: empty account id on {host}", p.id);
            }
            if !seen.insert((host.clone(), account.clone())) {
                bail!("two principals link to the same account on host {host}");
            }
            out.push(OperatorLink {
                principal: PrincipalId(p.id.clone()),
                host: h,
                account,
            });
        }
    }
    Ok(out)
}

/// The explicit grants of the config, bound to stable repo keys
/// (`host` + the configured host repo id; never a display name).
pub fn desired_grants(cfg: &Config) -> Result<Vec<(PrincipalId, AclUnit)>> {
    let mut out = Vec::new();
    for g in &cfg.grants {
        let key = RepoKey::new(
            HostId::new(g.host.clone()).map_err(|e| anyhow::anyhow!("{e}"))?,
            HostRepoId::new(g.repo.clone()).map_err(|e| anyhow::anyhow!("{e}"))?,
        );
        for p in &g.principals {
            out.push((PrincipalId(p.clone()), AclUnit::Repo { repo: key.clone() }));
        }
    }
    Ok(out)
}

/// What [`apply`] did.
#[derive(Debug, Clone, Default)]
pub struct Applied {
    pub links: Reconciled,
    pub grants: Reconciled,
    /// Grants whose repo the store does not know yet (applied once the
    /// repo is discovered and `apply` runs again).
    pub deferred_grants: usize,
    /// IdP links deleted because they expired (design `deploy.md` §2.6).
    pub idp_links_expired: usize,
}

/// Register the configured hosts and reconcile operator links and config
/// grants into the store. Only a process with the sync role calls this
/// (review M3): the config's links and grants are written by one process,
/// so a replica started with an older config cannot write back what the
/// operator removed. Other processes call [`register`].
pub fn apply(
    store: &mut Store,
    cfg: &Config,
    resolver: &dyn AccountResolver,
    now: UnixMillis,
) -> Result<Applied> {
    // A key that cannot be read desires no enrolled link (fail closed);
    // the config's own links and revocations still apply.
    let key = cfg.enrollment_key().ok().flatten();
    apply_with(store, cfg, resolver, key.as_ref(), now)
}

/// [`apply`] with the enrollment key read once by the caller (the sync
/// role reads it at start). In static mode with a key, the active enrolled
/// links join the config's (R124 `team-eval.md` §1.4); otherwise every
/// `eval:` link row is deleted.
pub fn apply_with(
    store: &mut Store,
    cfg: &Config,
    resolver: &dyn AccountResolver,
    key: Option<&lanternfish_scm::store::EnrollKey>,
    now: UnixMillis,
) -> Result<Applied> {
    let idp_links_expired = register(store, cfg, now)?;
    let hosts: Vec<String> = cfg.hosts.iter().map(|h| h.id.clone()).collect();
    let enrolled = lanternfish_scm::store::EnrolledDesire {
        key: key.filter(|_| cfg.auth.mode == crate::config::AuthMode::Static),
        hosts: &hosts,
    };
    let links =
        store.reconcile_operator_links_with(&desired_links(cfg, resolver)?, &enrolled, now)?;
    let mut grants = desired_grants(cfg)?;
    let before = grants.len();
    let mut known = Vec::with_capacity(grants.len());
    for (p, u) in grants.drain(..) {
        if store.repo(u.repo())?.is_some() {
            known.push((p, u));
        }
    }
    let deferred_grants = before - known.len();
    let grants = store.reconcile_explicit_grants("config", &known, now)?;
    Ok(Applied {
        links,
        grants,
        deferred_grants,
        idp_links_expired,
    })
}

/// What every process may write from its config (review M3): the
/// configured hosts, registered when missing (no access follows from a
/// host alone; the IdP link writer needs them), and the deletion of expired
/// IdP links (only narrows). Never links or grants. Returns how many IdP
/// links expired.
pub fn register(store: &mut Store, cfg: &Config, now: UnixMillis) -> Result<usize> {
    for h in &cfg.hosts {
        let id = HostId::new(h.id.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
        let kind = h
            .host_kind()
            .with_context(|| format!("host {}: kind", h.id))?;
        // An existing record (with probed caps) is kept; only a missing
        // host is registered with its research defaults.
        let configured_origin = if kind == HostKind::Gerrit {
            Some(
                lanternfish_scm::http::gerrit_origin(&h.base_url)
                    .with_context(|| format!("host {}: invalid Gerrit origin", h.id))?,
            )
        } else {
            None
        };
        let stored = match store.host(&id)? {
            Some(stored) => stored,
            None => {
                store.insert_host_if_absent(
                    &HostRecord {
                        id: id.clone(),
                        base_url: h.base_url.clone(),
                        caps: HostCaps::defaults(kind),
                        guard_mode: GuardMode::FailClosed,
                    },
                    now,
                )?;
                store.host(&id)?.context("registered host missing")?
            }
        };
        if stored.caps.kind != kind {
            bail!(
                "host {}: configured kind {kind:?} disagrees with the store",
                h.id
            );
        }
        if let Some(origin) = configured_origin
            && lanternfish_scm::http::gerrit_origin(&stored.base_url) != Some(origin)
        {
            bail!(
                "host {}: configured Gerrit origin disagrees with the stored origin; see the Gerrit migration procedure in the operator guide",
                h.id
            );
        }
    }
    // Expired IdP links are a revocation: delete them in every round.
    Ok(store.expire_idp_links(now)?)
}

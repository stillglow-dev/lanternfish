//! Repo-centric permission sync for Services and Server (design §20.4,
//! §20.5; slices A3 + A4).
//!
//! Per repo, a grant is `Account(storage_key)` for a **linked** account
//! ([`AdoHost::set_links`]) that passes every gate:
//! 1. Git `GenericRead` on `repoV2/{P}/{R}` (client evaluator Allow, and a
//!    host-path answer on the effective chain with no effective Deny; no
//!    host answer at all is no grant, disclosed `ado_host_path_silent`);
//! 2. Project `GENERIC_READ` on the project token (the same two paths);
//! 3. access level Basic or higher (Services: user entitlements; Server:
//!    the operator's declaration, [`ServerAccess`]);
//! 4. Allow on every **triggered** ref token of the repo (§20.4 branch
//!    rule): a GenericRead Deny or broken inheritance under `refs/`.
//!
//! Only linked accounts are evaluated: the host path (descriptor-filtered
//! ACL Query) needs the descriptors, and a grant to an unlinked account
//! reaches no principal anyway. A link added later is granted at the next
//! sweep (an under-grant, never a leak). With no links set, no account is
//! granted.
//!
//! Public projects add `Anonymous` only when nothing in the repo's chain
//! denies read (no GenericRead Deny on the effective chain, no triggered
//! ref, no GENERIC_READ Deny on the project) and no ACL on the repo or
//! project chain (other than the root `repoV2`) breaks inheritance, which
//! is how one repo of a public project is restricted; otherwise the repo is
//! evaluated as private and the snapshot says why (`lossy`).
//!
//! **Membership** comes from Identities `expandedDown` on both products.
//! A group is complete only if it is a native Azure DevOps group (or the
//! operator listed it in `complete_groups`), every member descriptor
//! resolves, and every nested group's own expansion is contained in the
//! parent's (the closure is verified, not assumed). A nested group whose
//! members the parent's expansion does not list (an expansion that stopped
//! at one level) makes the parent incomplete; its members are still
//! unioned in. Entra (`aadgp.`) and Windows/AD groups are incomplete until
//! the stand answers §20.11 N5. The evaluator's rules then apply:
//! incomplete on the Allow side under-grants (disclosed); incomplete on the
//! Deny side grants no account; on a triggered ref token it makes the repo
//! `PermsUnreadable` (the daemon marks it `unsynced`).
//!
//! A per-sweep cache holds the namespace bits (for the process), the
//! project ACLs, identities, expansions, links and entitlements;
//! [`AdoHost::begin_perm_sweep`] clears it, and it also expires after
//! `perm_cache_ttl`. A snapshot's `as_of` is the earliest read it used.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::error::{HostError, RequestContext};
use crate::host::{GroupSnapshot, Identity};
use crate::http::Request;
use crate::model::{
    AclUnit, Grant, Granularity, HostGroup, HostRepoId, LossReason, PermSnapshot, SnapshotScope,
    Subject, UnixMillis, Visibility,
};

use super::acl::{
    self, Ace, Acl, AclSet, Decision, GIT_NAMESPACE, GIT_READ, Members, PROJECT_NAMESPACE,
    PROJECT_READ, canon,
};
use super::client::Flags;
use super::wire::{self, WAcl, WEntitlementPage, WIdentity, WNamespace, WProject};
use super::{AdoFlavor, AdoHost, Svc, parse_json, parse_list, protocol};

/// Loss reasons (`LossReason::Other`) this module discloses.
pub const LOSS_REF_DENY: &str = "ado_ref_read_deny";
pub const LOSS_UNKNOWN_DENY: &str = "ado_unknown_deny_membership";
pub const LOSS_ACCESS_UNDECLARED: &str = "ado_access_levels_undeclared";
pub const LOSS_ENTITLEMENTS_UNREAD: &str = "ado_entitlements_unreadable";
pub const LOSS_LINK_UNRESOLVED: &str = "ado_link_unresolved";
pub const LOSS_DISAGREE: &str = "ado_eval_disagree";
pub const LOSS_PUBLIC_WITH_DENY: &str = "ado_public_with_deny";
pub const LOSS_NO_LINKS: &str = "ado_no_links";
/// The host path gave no answer for a linked account: never a grant on
/// the client evaluator alone (a hidden "Deny (system)", §20.4).
pub const LOSS_HOST_SILENT: &str = "ado_host_path_silent";

/// Nested-group depth the closure follows before calling a group
/// incomplete **[T]**.
const MAX_NESTING: usize = 16;

/// How Server access levels are known (design §20.5): no documented REST
/// API reads them, so the operator declares.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ServerAccess {
    /// No declaration: no account grants (Anonymous on public projects
    /// only), disclosed.
    #[default]
    Undeclared,
    /// Every identity with repo Read has Basic or higher.
    OperatorAttestsBasic,
    /// Members of these groups (legacy descriptors) are Stakeholders and
    /// are denied; an incomplete one denies every account.
    StakeholderGroups(Vec<String>),
}

/// A resolved identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IdentRec {
    /// Storage key (lowercase GUID).
    pub id: String,
    /// Canonical legacy descriptor.
    pub descriptor: String,
    pub container: bool,
    pub active: bool,
    pub native_group: bool,
}

/// A group is native only when the host says so in a way an Entra or AD
/// group cannot imitate. Services: Entra groups also carry a
/// `Microsoft.TeamFoundation.Identity;S-1-9-…` legacy descriptor, so only
/// a `vssgp.` subject descriptor marks a native group; a missing one is
/// not native (incomplete, fail closed). Server has no subject descriptors
/// on every version, so an empty one is accepted there.
fn ident_rec(w: &WIdentity, flavor: AdoFlavor) -> Option<IdentRec> {
    let id = wire::guid(&w.id)?;
    let descriptor = canon(&w.descriptor.text());
    if descriptor.is_empty() || descriptor.len() > 1024 {
        return None;
    }
    let subject = canon(w.subject_descriptor.as_deref().unwrap_or(""));
    let subject_native = match flavor {
        AdoFlavor::Services => subject.starts_with("vssgp."),
        AdoFlavor::Server => subject.is_empty() || subject.starts_with("vssgp."),
    };
    let native_group = w.is_container
        && descriptor.starts_with("microsoft.teamfoundation.identity;")
        && subject_native;
    Some(IdentRec {
        id,
        descriptor,
        container: w.is_container,
        active: w.is_active,
        native_group,
    })
}

#[derive(Debug, Clone)]
pub(super) struct Expansion {
    pub members: BTreeSet<String>,
    pub complete: bool,
}

/// One project's ACLs and host-path answers.
#[derive(Debug)]
pub(super) struct ProjectPerms {
    pub git: AclSet,
    pub proj: AclSet,
    /// (canonical token, canonical descriptor) → (effectiveAllow, effectiveDeny).
    pub host: BTreeMap<(String, String), (i64, i64)>,
    pub as_of: UnixMillis,
}

/// The per-sweep cache (module docs).
#[derive(Debug, Default)]
pub(super) struct PermCache {
    pub started_ms: Option<u64>,
    pub root: Option<(Arc<AclSet>, UnixMillis)>,
    pub projects: BTreeMap<String, Arc<ProjectPerms>>,
    pub idents: BTreeMap<String, Option<IdentRec>>,
    pub expansions: BTreeMap<String, Expansion>,
    pub links: Option<(Arc<BTreeMap<String, IdentRec>>, UnixMillis)>,
    /// Passing storage keys, or `None` when entitlements could not be read.
    pub entitlements: Option<(Option<Arc<BTreeSet<String>>>, UnixMillis)>,
    /// Canonical descriptor → the text the host sent (queries echo the
    /// host's own spelling; canonical forms are keys only).
    pub orig: BTreeMap<String, String>,
}

impl PermCache {
    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Gate 3 for one account.
type AccessGate = Box<dyn Fn(&IdentRec) -> bool + Send>;

fn min_t(a: UnixMillis, b: UnixMillis) -> UnixMillis {
    if a.0 <= b.0 { a } else { b }
}

impl AdoHost {
    /// The storage keys of the linked accounts on this host (the daemon
    /// sets them every round). Only these are evaluated (module docs).
    pub fn set_links(&self, storage_keys: &[String]) -> Result<(), HostError> {
        let mut v = BTreeSet::new();
        for k in storage_keys {
            v.insert(
                wire::guid(k).ok_or_else(|| protocol("an ADO link must be a storage-key GUID"))?,
            );
        }
        let mut l = self.links.lock().expect("links");
        if l.as_ref() != Some(&v) {
            *l = Some(v);
            self.perm_cache.lock().expect("perm cache").links = None;
        }
        Ok(())
    }

    /// Start a permission sweep: forget every cached read but the
    /// namespace bits.
    pub fn begin_perm_sweep(&self) {
        let mut c = self.perm_cache.lock().expect("perm cache");
        c.clear();
        c.started_ms = Some((self.clock)());
    }

    /// Disagreements between the client evaluator and the host path
    /// (`scm_ado_eval_disagree_total`).
    pub fn eval_disagreements(&self) -> u64 {
        self.eval_disagree.load(Ordering::Relaxed)
    }

    /// Record a descriptor as the host spelled it; returns its key.
    fn note(&self, d: &str) -> String {
        let c = canon(d);
        self.perm_cache
            .lock()
            .expect("perm cache")
            .orig
            .entry(c.clone())
            .or_insert_with(|| d.to_string());
        c
    }

    /// The host's spelling of a canonical descriptor.
    fn spelled(&self, c: &str) -> String {
        self.perm_cache
            .lock()
            .expect("perm cache")
            .orig
            .get(c)
            .cloned()
            .unwrap_or_else(|| c.to_string())
    }

    fn expire_perm_cache(&self) {
        let now = (self.clock)();
        let mut c = self.perm_cache.lock().expect("perm cache");
        let ttl = self.cfg.perm_cache_ttl.as_millis() as u64;
        match c.started_ms {
            Some(s) if now.saturating_sub(s) <= ttl => {}
            _ => {
                c.clear();
                c.started_ms = Some(now);
            }
        }
    }

    async fn get_perm<T: serde::de::DeserializeOwned>(
        &self,
        iid: &crate::model::IdentityId,
        svc: Svc,
        op: &'static str,
        path: String,
        ctx: RequestContext,
        endpoint: &str,
    ) -> Result<Vec<T>, HostError> {
        let resp = self
            .call_on(
                svc,
                iid,
                op,
                Request::get(path),
                ctx,
                Flags {
                    perm_endpoint: true,
                },
            )
            .await?;
        parse_list(&resp, endpoint)
    }

    /// GenericRead and GENERIC_READ, by name (process-wide).
    /// `ctx` is the repo's resource context, so a refused namespaces read
    /// (a narrowed PAT after a restart) makes the repo `PermsUnreadable`.
    pub(super) async fn perm_bits(
        &self,
        iid: &crate::model::IdentityId,
        ctx: RequestContext,
    ) -> Result<(i64, i64), HostError> {
        if let Some(b) = *self.bits.lock().expect("bits") {
            return Ok(b);
        }
        let ver = self.api_version(iid).await?.as_str();
        let mut out = [0i64; 2];
        for (i, (ns, name)) in [(GIT_NAMESPACE, GIT_READ), (PROJECT_NAMESPACE, PROJECT_READ)]
            .into_iter()
            .enumerate()
        {
            let endpoint = "/_apis/securitynamespaces/{id}";
            let path = self.url(&format!("/_apis/securitynamespaces/{ns}"), &[], ver);
            let resp = self
                .call(
                    iid,
                    "sync_perms_repo",
                    Request::get(path),
                    ctx.clone(),
                    Flags {
                        perm_endpoint: true,
                    },
                )
                .await?;
            let nss: Vec<WNamespace> = parse_list(&resp, endpoint)?;
            let n = nss
                .iter()
                .find(|n| wire::guid(&n.namespace_id).as_deref() == Some(ns))
                .ok_or_else(|| protocol(format!("{endpoint}: namespace {ns} missing")))?;
            let actions: Vec<(String, i64)> =
                n.actions.iter().map(|a| (a.name.clone(), a.bit)).collect();
            out[i] = acl::resolve_bit(&actions, name).ok_or_else(|| {
                protocol(format!(
                    "{endpoint}: action {name} missing, repeated or not one bit; refusing to guess"
                ))
            })?;
        }
        let b = (out[0], out[1]);
        *self.bits.lock().expect("bits") = Some(b);
        Ok(b)
    }

    fn to_acls(
        &self,
        acls: Vec<WAcl>,
        endpoint: &str,
        check: impl Fn(&str) -> bool,
    ) -> Result<AclSet, HostError> {
        let mut s = AclSet::default();
        for a in acls {
            let t = canon(&a.token);
            if !check(&t) {
                return Err(protocol(format!("{endpoint}: an ACL for another token")));
            }
            let mut out = Acl {
                inherit: a.inherit,
                aces: BTreeMap::new(),
            };
            for (d, ace) in a.aces {
                out.aces.insert(
                    self.note(&d),
                    Ace {
                        allow: ace.allow,
                        deny: ace.deny,
                    },
                );
            }
            if s.acls.insert(t, out).is_some() {
                return Err(protocol(format!("{endpoint}: token repeated")));
            }
        }
        Ok(s)
    }

    /// One ACL Query (module docs). `descriptors` filters ACEs and adds the
    /// extended info (the host path).
    async fn acl_query(
        &self,
        iid: &crate::model::IdentityId,
        ctx: RequestContext,
        ns: &str,
        token: &str,
        recurse: bool,
        descriptors: Option<&[String]>,
    ) -> Result<Vec<WAcl>, HostError> {
        let ver = self.api_version(iid).await?.as_str();
        let joined = descriptors.map(|d| d.join(","));
        let mut q: Vec<(&str, &str)> = vec![("token", token)];
        if let Some(j) = &joined {
            q.push(("descriptors", j));
            q.push(("includeExtendedInfo", "true"));
        }
        if recurse {
            q.push(("recurse", "true"));
        }
        let path = self.url(&format!("/_apis/accesscontrollists/{ns}"), &q, ver);
        self.get_perm(
            iid,
            Svc::Core,
            "sync_perms_repo",
            path,
            ctx,
            "/_apis/accesscontrollists/{ns}",
        )
        .await
    }

    async fn root_acls(
        &self,
        iid: &crate::model::IdentityId,
        ctx: RequestContext,
    ) -> Result<(Arc<AclSet>, UnixMillis), HostError> {
        if let Some(r) = self.perm_cache.lock().expect("perm cache").root.clone() {
            return Ok(r);
        }
        let t = UnixMillis::now();
        let raw = self
            .acl_query(iid, ctx, GIT_NAMESPACE, "repoV2", false, None)
            .await?;
        let s = Arc::new(self.to_acls(raw, "repoV2", |t| t == "repov2")?);
        self.perm_cache.lock().expect("perm cache").root = Some((s.clone(), t));
        Ok((s, t))
    }

    async fn project_perms(
        &self,
        iid: &crate::model::IdentityId,
        ctx: RequestContext,
        pid: &str,
        links: &BTreeMap<String, IdentRec>,
    ) -> Result<Arc<ProjectPerms>, HostError> {
        if let Some(p) = self
            .perm_cache
            .lock()
            .expect("perm cache")
            .projects
            .get(pid)
            .cloned()
        {
            return Ok(p);
        }
        let (root, root_t) = self.root_acls(iid, ctx.clone()).await?;
        let t = UnixMillis::now();
        let ptok = acl::project_token(pid);
        let ptok_c = canon(&ptok);
        let raw = self
            .acl_query(iid, ctx.clone(), GIT_NAMESPACE, &ptok, true, None)
            .await?;
        let mut git = self.to_acls(raw, "repoV2/{p}", |x| {
            x == ptok_c || x.starts_with(&format!("{ptok_c}/"))
        })?;
        for (k, v) in &root.acls {
            git.acls.insert(k.clone(), v.clone());
        }
        let ntok = acl::project_ns_token(pid);
        let ntok_c = canon(&ntok);
        let raw = self
            .acl_query(iid, ctx.clone(), PROJECT_NAMESPACE, &ntok, false, None)
            .await?;
        let proj = self.to_acls(raw, "$PROJECT", |x| x == ntok_c)?;
        // Host path: descriptor-filtered, with extended info.
        let mut host = BTreeMap::new();
        let descs: Vec<String> = links
            .values()
            .map(|r| self.spelled(&r.descriptor))
            .collect();
        for batch in descs.chunks(self.cfg.descriptor_batch.max(1)) {
            for (ns, tok, git_ns) in [
                (GIT_NAMESPACE, &ptok, true),
                (PROJECT_NAMESPACE, &ntok, false),
            ] {
                let raw = self
                    .acl_query(iid, ctx.clone(), ns, tok, git_ns, Some(batch))
                    .await?;
                for a in raw {
                    let tk = canon(&a.token);
                    let ok = if git_ns {
                        tk == ptok_c || tk.starts_with(&format!("{ptok_c}/"))
                    } else {
                        tk == ntok_c
                    };
                    if !ok {
                        return Err(protocol("host-path ACL for another token"));
                    }
                    for (d, ace) in a.aces {
                        if let Some(x) = ace.extended {
                            host.insert(
                                (tk.clone(), canon(&d)),
                                (x.effective_allow, x.effective_deny),
                            );
                        }
                    }
                }
            }
        }
        let p = Arc::new(ProjectPerms {
            git,
            proj,
            host,
            as_of: min_t(t, root_t),
        });
        self.perm_cache
            .lock()
            .expect("perm cache")
            .projects
            .insert(pid.to_string(), p.clone());
        Ok(p)
    }

    /// Resolve identities by descriptor (cached). Missing → `None`.
    async fn resolve_descriptors(
        &self,
        iid: &crate::model::IdentityId,
        ctx: RequestContext,
        descs: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Option<IdentRec>>, HostError> {
        let mut out = BTreeMap::new();
        let mut todo = Vec::new();
        {
            let c = self.perm_cache.lock().expect("perm cache");
            for d in descs {
                match c.idents.get(d) {
                    Some(r) => {
                        out.insert(d.clone(), r.clone());
                    }
                    None => todo.push(d.clone()),
                }
            }
        }
        let ver = self.api_version(iid).await?.as_str();
        for batch in todo.chunks(self.cfg.descriptor_batch.max(1)) {
            let joined = batch
                .iter()
                .map(|d| self.spelled(d))
                .collect::<Vec<_>>()
                .join(",");
            let path = self.url(
                "/_apis/identities",
                &[("descriptors", &joined), ("queryMembership", "none")],
                ver,
            );
            let got: Vec<Option<WIdentity>> = self
                .get_perm(
                    iid,
                    Svc::Vssps,
                    "expand_group",
                    path,
                    ctx.clone(),
                    "/_apis/identities",
                )
                .await?;
            let mut found = BTreeMap::new();
            for w in got.into_iter().flatten() {
                self.note(&w.descriptor.text());
                if let Some(r) = ident_rec(&w, self.cfg.flavor) {
                    found.insert(r.descriptor.clone(), r);
                }
            }
            let mut c = self.perm_cache.lock().expect("perm cache");
            for d in batch {
                let r = found.remove(d);
                c.idents.insert(d.clone(), r.clone());
                out.insert(d.clone(), r);
            }
        }
        Ok(out)
    }

    /// The verified closure of group `g` (module docs).
    fn expand<'a>(
        &'a self,
        iid: &'a crate::model::IdentityId,
        ctx: RequestContext,
        g: String,
        stack: Vec<String>,
    ) -> crate::host::BoxFut<'a, Result<Expansion, HostError>> {
        Box::pin(async move {
            if let Some(e) = self
                .perm_cache
                .lock()
                .expect("perm cache")
                .expansions
                .get(&g)
            {
                return Ok(e.clone());
            }
            if stack.len() >= MAX_NESTING || stack.contains(&g) {
                return Ok(Expansion {
                    members: BTreeSet::new(),
                    complete: false,
                });
            }
            let ver = self.api_version(iid).await?.as_str();
            let path = self.url(
                "/_apis/identities",
                &[
                    ("descriptors", &self.spelled(&g)),
                    ("queryMembership", "expandedDown"),
                ],
                ver,
            );
            let got: Vec<Option<WIdentity>> = self
                .get_perm(
                    iid,
                    Svc::Vssps,
                    "expand_group",
                    path,
                    ctx.clone(),
                    "/_apis/identities",
                )
                .await?;
            let me = got
                .into_iter()
                .flatten()
                .find(|w| canon(&w.descriptor.text()) == g);
            let Some(me) = me else {
                let e = Expansion {
                    members: BTreeSet::new(),
                    complete: false,
                };
                self.perm_cache
                    .lock()
                    .expect("perm cache")
                    .expansions
                    .insert(g, e.clone());
                return Ok(e);
            };
            let rec = ident_rec(&me, self.cfg.flavor);
            let declared = self.cfg.complete_groups.iter().any(|c| canon(c) == g);
            let mut complete = rec.as_ref().is_some_and(|r| r.native_group) || declared;
            let mut members: BTreeSet<String> =
                me.members.iter().map(|d| self.note(&d.text())).collect();
            members.remove(&g);
            let resolved = self.resolve_descriptors(iid, ctx.clone(), &members).await?;
            let mut stack2 = stack.clone();
            stack2.push(g.clone());
            for (d, r) in resolved {
                match r {
                    None => complete = false,
                    Some(r) if r.container => {
                        let sub = self
                            .expand(iid, ctx.clone(), d.clone(), stack2.clone())
                            .await?;
                        if !sub.complete || !sub.members.is_subset(&members) {
                            // The parent's expansion did not close over this
                            // nested group (or the nested one is lossy).
                            complete = false;
                        }
                        members.extend(sub.members);
                    }
                    Some(_) => {}
                }
            }
            let e = Expansion { members, complete };
            self.perm_cache
                .lock()
                .expect("perm cache")
                .expansions
                .insert(g, e.clone());
            Ok(e)
        })
    }

    /// The linked accounts, resolved by storage key (cached per sweep).
    async fn linked(
        &self,
        iid: &crate::model::IdentityId,
        ctx: RequestContext,
    ) -> Result<(Arc<BTreeMap<String, IdentRec>>, usize, UnixMillis), HostError> {
        let want: BTreeSet<String> = self
            .links
            .lock()
            .expect("links")
            .clone()
            .unwrap_or_default();
        if let Some((m, t)) = self.perm_cache.lock().expect("perm cache").links.clone() {
            return Ok((m.clone(), want.len().saturating_sub(m.len()), t));
        }
        let t = UnixMillis::now();
        let ver = self.api_version(iid).await?.as_str();
        let mut out = BTreeMap::new();
        let ids: Vec<String> = want.iter().cloned().collect();
        for batch in ids.chunks(self.cfg.descriptor_batch.max(1)) {
            let joined = batch.join(",");
            let path = self.url(
                "/_apis/identities",
                &[("identityIds", &joined), ("queryMembership", "none")],
                ver,
            );
            let got: Vec<Option<WIdentity>> = self
                .get_perm(
                    iid,
                    Svc::Vssps,
                    "expand_group",
                    path,
                    ctx.clone(),
                    "/_apis/identities",
                )
                .await?;
            for w in got.iter().flatten() {
                self.note(&w.descriptor.text());
            }
            for r in got
                .iter()
                .flatten()
                .filter_map(|w| ident_rec(w, self.cfg.flavor))
            {
                if want.contains(&r.id) && !r.container && r.active {
                    out.insert(r.id.clone(), r);
                }
            }
        }
        let m = Arc::new(out);
        self.perm_cache.lock().expect("perm cache").links = Some((m.clone(), t));
        Ok((m.clone(), want.len().saturating_sub(m.len()), t))
    }

    /// Services: storage keys at Basic or higher. `None` when the sync
    /// identity cannot read entitlements (then only Anonymous is granted).
    async fn entitlements(
        &self,
        iid: &crate::model::IdentityId,
    ) -> Result<(Option<Arc<BTreeSet<String>>>, UnixMillis), HostError> {
        if let Some(e) = self
            .perm_cache
            .lock()
            .expect("perm cache")
            .entitlements
            .clone()
        {
            return Ok(e);
        }
        let t = UnixMillis::now();
        let ctx = RequestContext::SyncIdentity {
            identity: iid.clone(),
        };
        let mut ok = BTreeSet::new();
        let mut token: Option<String> = None;
        let mut seen = BTreeSet::new();
        let mut pages = 0u32;
        let result: Result<(), HostError> = async {
            loop {
                pages += 1;
                if pages > self.cfg.max_pages {
                    return Err(protocol(
                        "userentitlements: too many pages; refusing a partial list",
                    ));
                }
                let mut q: Vec<(&str, &str)> = Vec::new();
                if let Some(tk) = &token {
                    q.push(("continuationToken", tk));
                }
                let path = self.url("/_apis/userentitlements", &q, "7.1");
                let resp = self
                    .call_on(
                        Svc::Vsaex,
                        iid,
                        "sync_perms_repo",
                        Request::get(path),
                        ctx.clone(),
                        Flags {
                            perm_endpoint: true,
                        },
                    )
                    .await?;
                let page: WEntitlementPage = parse_json(&resp, "/_apis/userentitlements")?;
                for e in &page.items {
                    let id = wire::guid(&e.id)
                        .ok_or_else(|| protocol("userentitlements: id is not a GUID"))?;
                    if !seen.insert(id.clone()) {
                        return Err(protocol("userentitlements: entry repeated"));
                    }
                    if e.access_level.as_ref().is_some_and(|a| a.basic_or_higher()) {
                        ok.insert(id);
                    }
                }
                match page.continuation.filter(|c| !c.is_empty()) {
                    None => return Ok(()),
                    Some(c) if !wire::valid_continuation(&c) || token.as_deref() == Some(&c) => {
                        return Err(protocol("userentitlements: continuation does not advance"));
                    }
                    Some(_) if page.items.is_empty() => {
                        return Err(protocol(
                            "userentitlements: empty page that is not the last",
                        ));
                    }
                    Some(c) => token = Some(c),
                }
            }
        }
        .await;
        let v = match result {
            Ok(()) => Some(Arc::new(ok)),
            // The sync identity may not read entitlements: no account
            // grants, disclosed (design §20.2 registration probe).
            Err(HostError::PermsUnreadable { .. } | HostError::CredentialFailure { .. }) => None,
            Err(e) => return Err(e),
        };
        self.perm_cache.lock().expect("perm cache").entitlements = Some((v.clone(), t));
        Ok((v, t))
    }

    /// The project (GUID, visibility) a repo is in, and when that
    /// visibility was read: the project listing's read time when it comes
    /// from the cached listing (which a failed listing leaves as it was),
    /// else the start of this repo read. A snapshot built on it is no
    /// fresher than that (F1, perm-freshness): a flip to private after it
    /// is not seen.
    async fn repo_project(
        &self,
        iid: &crate::model::IdentityId,
        repo: &HostRepoId,
    ) -> Result<(String, Visibility, UnixMillis), HostError> {
        let g = Self::repo_guid(repo)?;
        let pid = self.listing.lock().expect("listing").get(&g).cloned();
        let cached = |pid: &str| -> Option<(WProject, UnixMillis)> {
            self.projects
                .lock()
                .expect("projects")
                .as_ref()
                .and_then(|(ps, t)| ps.iter().find(|p| p.id == pid).map(|p| (p.clone(), *t)))
        };
        if let Some(pid) = pid
            && let Some((p, t)) = cached(&pid)
        {
            return Ok((pid, vis(&p), t));
        }
        let read_at = UnixMillis::now();
        let w = self.repo_raw(iid, repo).await?;
        // Get Repository may omit the project's visibility: the listing's
        // then (with its time), else private.
        if w.project.visibility.is_none()
            && let Some((p, t)) = cached(&w.project.id)
        {
            return Ok((w.project.id.clone(), vis(&p), t));
        }
        Ok((w.project.id.clone(), vis(&w.project), read_at))
    }

    pub(super) async fn sync_perms_repo_inner(
        &self,
        id: &Identity,
        repo: &HostRepoId,
    ) -> Result<PermSnapshot, HostError> {
        self.expire_perm_cache();
        let iid = &id.id;
        let resource = self.repo_ref(repo);
        let ctx = RequestContext::Resource {
            identity: iid.clone(),
            resource: resource.clone(),
        };
        let started = UnixMillis::now();
        let (gbit, pbit) = self.perm_bits(iid, ctx.clone()).await?;
        let (pid, visibility, vis_t) = self.repo_project(iid, repo).await?;
        let rg = Self::repo_guid(repo)?;
        let (links, unresolved_links, links_t) = self.linked(iid, ctx.clone()).await?;
        let pp = self.project_perms(iid, ctx.clone(), &pid, &links).await?;
        let mut as_of = min_t(min_t(min_t(started, vis_t), links_t), pp.as_of);
        let rtok = canon(&acl::repo_token(&pid, &rg));
        let ntok = canon(&acl::project_ns_token(&pid));
        let triggered = acl::triggered_refs(&pp.git, &rtok, gbit);

        // Every descriptor that can decide anything here.
        let mut descs = pp.git.chain_descriptors(&rtok);
        for t in &triggered {
            descs.extend(pp.git.chain_descriptors(t));
        }
        descs.extend(pp.proj.chain_descriptors(&ntok));
        let mut stakeholder: Vec<String> = Vec::new();
        if let (AdoFlavor::Server, ServerAccess::StakeholderGroups(gs)) =
            (self.cfg.flavor, &self.cfg.server_access)
        {
            stakeholder = gs.iter().map(|g| self.note(g)).collect();
            descs.extend(stakeholder.iter().cloned());
        }
        let resolved = self.resolve_descriptors(iid, ctx.clone(), &descs).await?;
        let mut members = Members::default();
        for (d, r) in &resolved {
            match r {
                None => {
                    members.incomplete.insert(d.clone());
                }
                Some(r) if r.container => {
                    let e = self.expand(iid, ctx.clone(), d.clone(), Vec::new()).await?;
                    if !e.complete {
                        members.incomplete.insert(d.clone());
                    }
                    members.groups.insert(d.clone(), e.members);
                }
                Some(_) => {}
            }
        }

        let mut lossy: BTreeSet<LossReason> = BTreeSet::new();
        // A Deny on a triggered ref token whose membership is unknown:
        // nobody can be shown Allow on that branch (§20.4).
        if triggered
            .iter()
            .any(|t| acl::unknown_deny(&pp.git, &members, t, gbit))
        {
            return Err(HostError::PermsUnreadable { resource });
        }

        // Gate 3.
        let mut access: Option<AccessGate> = None;
        match self.cfg.flavor {
            AdoFlavor::Services => {
                let (e, t) = self.entitlements(iid).await?;
                as_of = min_t(as_of, t);
                match e {
                    Some(set) => access = Some(Box::new(move |r: &IdentRec| set.contains(&r.id))),
                    None => {
                        lossy.insert(LossReason::Other(LOSS_ENTITLEMENTS_UNREAD.into()));
                    }
                }
            }
            AdoFlavor::Server => match &self.cfg.server_access {
                ServerAccess::Undeclared => {
                    lossy.insert(LossReason::Other(LOSS_ACCESS_UNDECLARED.into()));
                }
                ServerAccess::OperatorAttestsBasic => access = Some(Box::new(|_: &IdentRec| true)),
                ServerAccess::StakeholderGroups(_) => {
                    if stakeholder.iter().any(|g| members.incomplete.contains(g)) {
                        lossy.insert(LossReason::Other(LOSS_UNKNOWN_DENY.into()));
                    } else {
                        let sets: Vec<BTreeSet<String>> = stakeholder
                            .iter()
                            .map(|g| members.groups.get(g).cloned().unwrap_or_default())
                            .collect();
                        let gs = stakeholder.clone();
                        access = Some(Box::new(move |r: &IdentRec| {
                            !gs.contains(&r.descriptor)
                                && !sets.iter().any(|s| s.contains(&r.descriptor))
                        }));
                    }
                }
            },
        }

        let includes_groups = self.cfg.host_effective_includes_groups;
        // The host path's answer for `d` on `tok`: the nearest token on the
        // effective chain that has one (effective bits already include
        // what is inherited); the walk stops above an ACL that does not
        // inherit. `Err(true)` is a disagreement with a client Allow;
        // `Err(false)` is no answer at all, which never grants either (the
        // evaluator never stands alone, and host answers are untrusted).
        let host_ok = |set: &AclSet, tok: &str, d: &str, bit: i64| -> Result<(), bool> {
            for t in acl::chain(tok) {
                if let Some((allow, deny)) = pp.host.get(&(t.clone(), d.to_string())) {
                    if deny & bit != 0 || (includes_groups && allow & bit == 0) {
                        return Err(true);
                    }
                    return Ok(());
                }
                if set.acls.get(&t).is_some_and(|a| !a.inherit) {
                    break;
                }
            }
            Err(false)
        };

        let mut grants = Vec::new();
        let unit = AclUnit::Repo {
            repo: self.repo_key(&rg)?,
        };
        if links.is_empty() {
            lossy.insert(LossReason::Other(LOSS_NO_LINKS.into()));
        }
        if unresolved_links > 0 {
            lossy.insert(LossReason::Other(LOSS_LINK_UNRESOLVED.into()));
        }
        for (key, r) in links.iter() {
            let d = &r.descriptor;
            let mut ok = true;
            for (set, tok, bit) in [(&pp.git, &rtok, gbit), (&pp.proj, &ntok, pbit)] {
                match acl::decide(set, &members, d, tok, bit) {
                    Decision::Allow => {}
                    Decision::Deny => ok = false,
                    Decision::Unknown => {
                        ok = false;
                        lossy.insert(LossReason::Other(LOSS_UNKNOWN_DENY.into()));
                    }
                }
                if ok && let Err(disagree) = host_ok(set, tok, d, bit) {
                    ok = false;
                    if disagree {
                        self.eval_disagree.fetch_add(1, Ordering::Relaxed);
                        lossy.insert(LossReason::Other(LOSS_DISAGREE.into()));
                    } else {
                        lossy.insert(LossReason::Other(LOSS_HOST_SILENT.into()));
                    }
                }
            }
            if !ok {
                continue;
            }
            for t in &triggered {
                let client = acl::decide(&pp.git, &members, d, t, gbit) == Decision::Allow;
                let host = host_ok(&pp.git, t, d, gbit);
                if client && host == Err(false) {
                    lossy.insert(LossReason::Other(LOSS_HOST_SILENT.into()));
                }
                if !client || host.is_err() {
                    ok = false;
                    lossy.insert(LossReason::Other(LOSS_REF_DENY.into()));
                    break;
                }
            }
            if !ok {
                continue;
            }
            match &access {
                Some(f) if f(r) => grants.push(Grant {
                    subject: Subject::Account(key.clone()),
                    unit: unit.clone(),
                    level: None,
                    evidence_as_of: None,
                }),
                _ => {}
            }
        }
        // Allow-side groups of unknown membership: an under-grant.
        if acl::unknown_allow(&pp.git, &members, &rtok, gbit)
            || acl::unknown_allow(&pp.proj, &members, &ntok, pbit)
        {
            lossy.insert(match self.cfg.flavor {
                AdoFlavor::Services => LossReason::GraphDepth1,
                AdoFlavor::Server => LossReason::NestingUndocumented,
            });
        }
        if visibility == Visibility::Public {
            let any_deny = |set: &AclSet, tok: &str, bit: i64| {
                set.chain_descriptors(tok)
                    .iter()
                    .any(|d| set.eval_identity(tok, d, bit) == acl::Tri::Deny)
            };
            // Broken inheritance on the repo or project chain is how one
            // repo of a public project is restricted: the public default
            // no longer reaches it, so it is evaluated as private. The root
            // `repoV2` ACL has no parent and its flag cuts nothing off.
            let broken = |set: &AclSet, tok: &str, root: Option<&str>| {
                acl::chain(tok).iter().any(|t| {
                    Some(t.as_str()) != root && set.acls.get(t).is_some_and(|a| !a.inherit)
                })
            };
            if triggered.is_empty()
                && !any_deny(&pp.git, &rtok, gbit)
                && !any_deny(&pp.proj, &ntok, pbit)
                && !broken(&pp.git, &rtok, Some("repov2"))
                && !broken(&pp.proj, &ntok, None)
            {
                grants.push(Grant {
                    subject: Subject::Anonymous,
                    unit: unit.clone(),
                    level: None,
                    evidence_as_of: None,
                });
            } else {
                lossy.insert(LossReason::Other(LOSS_PUBLIC_WITH_DENY.into()));
            }
        }
        // `no links` alone is not a loss of the snapshot (nobody linked
        // can be under-granted); it is still disclosed in health.
        let real_loss = lossy
            .iter()
            .any(|l| l != &LossReason::Other(LOSS_NO_LINKS.into()));
        grants.sort();
        grants.dedup();
        Ok(PermSnapshot {
            scope: SnapshotScope::Repo {
                repo: self.repo_key(&rg)?,
            },
            as_of,
            granularity: Granularity::Repo,
            grants,
            visibility: Some(visibility),
            complete: !real_loss,
            lossy: lossy.into_iter().collect(),
            identity: iid.clone(),
        })
    }

    pub(super) async fn expand_group_inner(
        &self,
        id: &Identity,
        g: &HostGroup,
    ) -> Result<GroupSnapshot, HostError> {
        self.expire_perm_cache();
        let ctx = RequestContext::SyncIdentity {
            identity: id.id.clone(),
        };
        let t = UnixMillis::now();
        let d = canon(&g.group);
        let e = self.expand(&id.id, ctx.clone(), d, Vec::new()).await?;
        let resolved = self.resolve_descriptors(&id.id, ctx, &e.members).await?;
        let mut members: Vec<String> = resolved
            .values()
            .flatten()
            .filter(|r| !r.container && r.active)
            .map(|r| r.id.clone())
            .collect();
        members.sort();
        members.dedup();
        Ok(GroupSnapshot {
            group: g.clone(),
            members,
            as_of: t,
            complete: e.complete,
        })
    }
}

fn vis(p: &WProject) -> Visibility {
    if p.public() {
        Visibility::Public
    } else {
        Visibility::Private
    }
}

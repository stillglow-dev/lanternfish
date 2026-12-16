//! Azure DevOps permission sync and service hooks against a fake ADO
//! (design §20.4–§20.6, §20.12).
//!
//! No network: [`FakeAdo`] is an in-process `Transport` that answers from a
//! small model in the **documented shapes** of the REST reference (ACL
//! Query [AD19], Security Namespaces [AD13], Identities - Read Identities
//! [AD22], User Entitlements - Search [AD39], Service Hooks Subscriptions
//! [AD37]). Every identity is synthetic (`@example.test`, `S-1-9-0-*`
//! SIDs, zero-prefixed GUIDs). The model's host path reports each
//! descriptor's **own** explicit bits only (the pessimistic reading of
//! §20.11 N1); tests override it to force a disagreement.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use common::block_on;
use lanternfish_scm::cred::{IdentityRole, SecretRef};
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::host::{
    BoxFut, CodeHost, Delivery, Hint, Identity, ReceiverTarget, SubHealth, SubScope,
};
use lanternfish_scm::hosts::ado::auth::AdoCred;
use lanternfish_scm::hosts::ado::hooks::{HookAction, HookTracker, record_id};
use lanternfish_scm::hosts::ado::perms::{
    LOSS_ACCESS_UNDECLARED, LOSS_DISAGREE, LOSS_ENTITLEMENTS_UNREAD, LOSS_HOST_SILENT,
    LOSS_LINK_UNRESOLVED, LOSS_PUBLIC_WITH_DENY, LOSS_REF_DENY, LOSS_UNKNOWN_DENY, ServerAccess,
};
use lanternfish_scm::hosts::ado::{
    AdoConfig, AdoHost, AdoIdentity, AdoTransports, SERVICES_ORIGIN, VSAEX_ORIGIN, VSSPS_ORIGIN,
};
use lanternfish_scm::http::{Method, Request, Response, Transport, TransportError};
use lanternfish_scm::model::{
    HostGroup, HostId, HostRepoId, IdentityId, LossReason, PermSnapshot, Subject, Visibility,
};

const ORG: &str = "contoso-eng";
const SERVER_ORIGIN: &str = "https://ado.example.test";
const COLLECTION: &str = "/tfs/DefaultCollection";
const GIT_NS: &str = "2e9eb7ed-3c0a-47d4-87c1-0ffdd275fd87";
const PROJ_NS: &str = "52d39943-cb85-4d7f-8fa8-c6baac873819";
const READ: i64 = 2;
const P: &str = "00000000-0000-0000-0001-000000000001";
const P2: &str = "00000000-0000-0000-0001-000000000002";
const R: &str = "00000000-0000-0000-0002-00000000000a";
const R2: &str = "00000000-0000-0000-0002-00000000000b";
const TENANT: &str = "00000000-0000-0000-0000-0000000000a1";

fn uid(n: u32) -> String {
    format!("00000000-0000-0000-0003-{n:012x}")
}
fn udesc(n: u32) -> String {
    format!("Microsoft.IdentityModel.Claims.ClaimsIdentity;{TENANT}\\u{n}@example.test")
}
fn gdesc(n: u32) -> String {
    format!("Microsoft.TeamFoundation.Identity;S-1-9-0-0-{n}")
}
fn gid(n: u32) -> String {
    format!("00000000-0000-0000-0004-{n:012x}")
}

#[derive(Clone, Debug)]
struct Ident {
    id: String,
    desc: String,
    subject: String,
    container: bool,
    active: bool,
    direct: Vec<String>,
}

/// (inherit, [(descriptor, allow, deny)]).
type AclModel = (bool, Vec<(String, i64, i64)>);

#[derive(Default, Debug)]
struct Model {
    /// (ns, canonical token) → (inherit, [(descriptor, allow, deny)]).
    acls: BTreeMap<(String, String), AclModel>,
    idents: BTreeMap<String, Ident>,
    /// `Some(1)`: expandedDown stops after direct members (a depth-1
    /// expansion, the thing §20.5 must detect).
    expand_depth: Option<usize>,
    entitlements: Vec<(String, serde_json::Value)>,
    entitlement_status: u16,
    acl_status: u16,
    /// The host path answers descriptor-filtered queries with no ACLs.
    host_silent: bool,
    /// (token, descriptor) → (effectiveAllow, effectiveDeny) overrides.
    host_override: BTreeMap<(String, String), (i64, i64)>,
    repos: BTreeMap<String, (String, String)>,
    project_vis: BTreeMap<String, String>,
    subs: BTreeMap<String, (String, String)>,
    sub_bodies: Vec<serde_json::Value>,
    delivery_results: BTreeMap<String, Vec<(&'static str, u32)>>,
    hook_response: Option<Response>,
    history_response: Option<Response>,
    next_sub: u32,
    fail_post_after: Option<usize>,
    git_actions: Vec<(String, i64)>,
    /// ACL answers leave out `inheritPermissions`.
    omit_inherit: bool,
}

#[derive(Debug)]
struct FakeAdo {
    origin: String,
    prefix: String,
    m: Arc<Mutex<Model>>,
    log: Arc<Mutex<Vec<String>>>,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap();
            out.push(h);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn ok(v: serde_json::Value) -> Response {
    Response {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&v).unwrap(),
    }
}
fn status(s: u16) -> Response {
    Response {
        status: s,
        headers: vec![("content-type".into(), "application/json".into())],
        body: br#"{"message":"denied"}"#.to_vec(),
    }
}
fn list(items: Vec<serde_json::Value>) -> Response {
    ok(serde_json::json!({"count": items.len(), "value": items}))
}

fn chain(token: &str) -> Vec<String> {
    let mut out = vec![token.to_string()];
    let mut cur = token.to_string();
    while let Some((p, _)) = cur.clone().rsplit_once('/') {
        out.push(p.to_string());
        cur = p.to_string();
    }
    out
}

impl Model {
    fn ident_json(&self, i: &Ident, members: Vec<String>) -> serde_json::Value {
        let mut v = serde_json::json!({
            "id": i.id, "descriptor": i.desc, "subjectDescriptor": i.subject,
            "providerDisplayName": "synthetic", "isActive": i.active,
            "members": members, "memberOf": [], "memberIds": [],
            "properties": {}, "resourceVersion": 2, "metaTypeId": 0,
        });
        if i.container {
            v["isContainer"] = true.into();
        }
        // An empty model subject is a response that leaves the field out.
        if i.subject.is_empty() {
            v.as_object_mut().unwrap().remove("subjectDescriptor");
        }
        v
    }

    fn expand(&self, d: &str, depth: usize, out: &mut BTreeSet<String>) {
        if self.expand_depth.is_some_and(|m| depth >= m) {
            return;
        }
        if let Some(i) = self.idents.get(&d.to_ascii_lowercase()) {
            for m in &i.direct {
                if out.insert(m.clone()) {
                    self.expand(m, depth + 1, out);
                }
            }
        }
    }

    fn own_effective(&self, ns: &str, token: &str, d: &str) -> (i64, i64) {
        if let Some(o) = self
            .host_override
            .get(&(token.to_string(), d.to_ascii_lowercase()))
        {
            return *o;
        }
        for t in chain(token) {
            if let Some((inherit, aces)) = self.acls.get(&(ns.to_string(), t)) {
                if let Some((_, a, n)) = aces.iter().find(|(x, _, _)| x.eq_ignore_ascii_case(d)) {
                    if *a != 0 || *n != 0 {
                        return (*a & !*n, *n);
                    }
                }
                if !inherit {
                    break;
                }
            }
        }
        (0, 0)
    }

    fn answer(&mut self, req: &Request, prefix: &str) -> Response {
        let (path, query) = req
            .path_and_query
            .split_once('?')
            .unwrap_or((&req.path_and_query, ""));
        let q: BTreeMap<String, String> = query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), pct_decode(v)))
            .collect();
        let path = path.strip_prefix(prefix).expect("prefix");
        if path == "/_apis/projects" {
            // One page: an `$skip` past the first entry is the empty end.
            if q.get("$skip").is_some_and(|k| k != "0") {
                return list(vec![]);
            }
            let mut p = serde_json::json!({"id": P, "name": "Fabrikam", "state": "wellFormed"});
            if let Some(v) = self.project_vis.get(P) {
                p["visibility"] = serde_json::json!(v);
            }
            return list(vec![p]);
        }
        if let Some(pid) = path
            .strip_suffix("/_apis/git/repositories")
            .and_then(|x| x.strip_prefix('/'))
        {
            let vis = self
                .project_vis
                .get(pid)
                .cloned()
                .unwrap_or("private".into());
            let items = self
                .repos
                .iter()
                .filter(|(_, (p, _))| p == pid)
                .map(|(g, (p, name))| {
                    serde_json::json!({"id": g, "name": name,
                        "project": {"id": p, "name": "Fabrikam", "state": "wellFormed", "visibility": vis}})
                })
                .collect();
            return list(items);
        }
        if let Some(ns) = path.strip_prefix("/_apis/securitynamespaces/") {
            let actions: Vec<serde_json::Value> = if ns == GIT_NS {
                self.git_actions
                    .iter()
                    .map(|(n, b)| serde_json::json!({"bit": b, "name": n, "displayName": n}))
                    .collect()
            } else {
                vec![
                    serde_json::json!({"bit": 1, "name": "GENERIC_READ", "displayName": "View"}),
                    serde_json::json!({"bit": 2, "name": "GENERIC_WRITE", "displayName": "Edit"}),
                ]
            };
            return list(vec![serde_json::json!({
                "namespaceId": ns, "name": "x", "separatorValue": "/", "actions": actions,
            })]);
        }
        if let Some(ns) = path.strip_prefix("/_apis/accesscontrollists/") {
            if self.acl_status != 200 {
                return status(self.acl_status);
            }
            let token = q["token"].to_ascii_lowercase();
            if self.host_silent && q.contains_key("descriptors") {
                return list(vec![]);
            }
            let recurse = q.get("recurse").is_some_and(|v| v == "true");
            let filter: Option<Vec<String>> = q
                .get("descriptors")
                .map(|d| d.split(',').map(|x| x.to_ascii_lowercase()).collect());
            let mut out = Vec::new();
            for ((n, t), (inherit, aces)) in &self.acls {
                if n != ns {
                    continue;
                }
                let hit = *t == token || (recurse && t.starts_with(&format!("{token}/")));
                if !hit {
                    continue;
                }
                let mut dict = serde_json::Map::new();
                match &filter {
                    None => {
                        for (d, a, x) in aces {
                            dict.insert(
                                d.clone(),
                                serde_json::json!({"descriptor": d, "allow": a, "deny": x}),
                            );
                        }
                    }
                    Some(f) => {
                        for d in f {
                            let (ea, ed) = self.own_effective(ns, t, d);
                            let own = aces.iter().find(|(x, _, _)| x.eq_ignore_ascii_case(d));
                            dict.insert(
                                d.clone(),
                                serde_json::json!({"descriptor": d,
                                    "allow": own.map_or(0, |o| o.1), "deny": own.map_or(0, |o| o.2),
                                    "extendedInfo": {"effectiveAllow": ea, "effectiveDeny": ed}}),
                            );
                        }
                    }
                }
                let mut acl = serde_json::json!({
                    "inheritPermissions": inherit, "token": t, "acesDictionary": dict,
                    "includeExtendedInfo": filter.is_some(),
                });
                if self.omit_inherit {
                    acl.as_object_mut().unwrap().remove("inheritPermissions");
                }
                out.push(acl);
            }
            return list(out);
        }
        if path == "/_apis/identities" {
            let membership = q.get("queryMembership").cloned().unwrap_or_default();
            let mut out = Vec::new();
            if let Some(ids) = q.get("identityIds") {
                for id in ids.split(',') {
                    match self.idents.values().find(|i| i.id == id) {
                        Some(i) => out.push(self.ident_json(i, vec![])),
                        None => out.push(serde_json::Value::Null),
                    }
                }
            } else {
                for d in q["descriptors"].split(',') {
                    match self.idents.get(&d.to_ascii_lowercase()) {
                        Some(i) => {
                            let members = if membership == "expandedDown" {
                                let mut s = BTreeSet::new();
                                self.expand(&i.desc, 0, &mut s);
                                s.into_iter().collect()
                            } else {
                                vec![]
                            };
                            out.push(self.ident_json(i, members));
                        }
                        None => out.push(serde_json::Value::Null),
                    }
                }
            }
            return list(out);
        }
        if path == "/_apis/userentitlements" {
            if self.entitlement_status != 200 {
                return status(self.entitlement_status);
            }
            let items: Vec<serde_json::Value> = self
                .entitlements
                .iter()
                .map(|(id, al)| serde_json::json!({"id": id, "accessLevel": al}))
                .collect();
            return ok(
                serde_json::json!({"items": items, "continuationToken": null, "totalCount": items.len()}),
            );
        }
        if let Some(g) = path.strip_prefix("/_apis/git/repositories/") {
            let Some((pid, name)) = self.repos.get(g) else {
                return status(404);
            };
            let vis = self
                .project_vis
                .get(pid)
                .cloned()
                .unwrap_or("private".into());
            return ok(serde_json::json!({"id": g, "name": name,
                "project": {"id": pid, "name": "Fabrikam", "state": "wellFormed", "visibility": vis}}));
        }
        if path == "/_apis/hooks/subscriptions" && req.method == Method::Post {
            if self
                .fail_post_after
                .is_some_and(|n| self.sub_bodies.len() >= n)
            {
                return status(403);
            }
            let body: serde_json::Value =
                serde_json::from_slice(req.body.as_ref().unwrap()).unwrap();
            self.next_sub += 1;
            let id = format!("00000000-0000-0000-0005-{:012x}", self.next_sub);
            let ev = body["eventType"].as_str().unwrap().to_string();
            self.subs.insert(id.clone(), (ev.clone(), "enabled".into()));
            self.sub_bodies.push(body);
            return ok(
                serde_json::json!({"id": id, "status": "enabled", "eventType": ev,
                "consumerInputs": {"basicAuthPassword": "********"}}),
            );
        }
        if path == "/_apis/hooks/notificationsquery" {
            assert_eq!(req.method, Method::Post);
            let body: serde_json::Value =
                serde_json::from_slice(req.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["includeDetails"], false);
            let date = |k: &str| {
                lanternfish_scm::hosts::gitea::wire::parse_rfc3339(body[k].as_str().unwrap())
                    .unwrap()
            };
            assert_eq!(date("maxCreatedDate") - date("minCreatedDate"), 3_600_000);
            if let Some(resp) = &self.history_response {
                return resp.clone();
            }
            let ids = body["subscriptionIds"].as_array().unwrap();
            let mut summary = Vec::new();
            for id in ids {
                let id = id.as_str().unwrap();
                assert!(self.subs.contains_key(id));
                let results = self
                    .delivery_results
                    .get(id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[("succeeded", 1)]);
                let counts: Vec<_> = results
                    .iter()
                    .map(|(result, n)| serde_json::json!({"result":result, "notificationCount":n}))
                    .collect();
                summary.push(serde_json::json!({"subscriptionId":id,"results":counts}));
            }
            return ok(serde_json::json!({"summary":summary}));
        }
        if let Some(id) = path.strip_prefix("/_apis/hooks/subscriptions/") {
            if let Some(resp) = &self.hook_response {
                return resp.clone();
            }
            return match req.method {
                Method::Delete => {
                    self.subs.remove(id);
                    Response {
                        status: 204,
                        headers: vec![],
                        body: vec![],
                    }
                }
                _ => match self.subs.get(id) {
                    Some((ev, st)) => {
                        ok(serde_json::json!({"id": id, "status": st, "eventType": ev}))
                    }
                    None => status(404),
                },
            };
        }
        Response {
            status: 599,
            headers: vec![],
            body: b"no model answer".to_vec(),
        }
    }
}

impl Transport for FakeAdo {
    fn origin(&self) -> &str {
        &self.origin
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        self.log.lock().unwrap().push(format!(
            "{} {}{}",
            req.method.as_str(),
            self.origin,
            req.path_and_query
        ));
        let r = self.m.lock().unwrap().answer(&req, &self.prefix);
        Box::pin(std::future::ready(Ok(r)))
    }
}

struct Stand {
    m: Arc<Mutex<Model>>,
    log: Arc<Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
    secret: SecretRef,
}

impl Stand {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("pat");
        std::fs::write(&p, "patvalue0123456789\n").unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let hook = dir.path().join("hook");
        std::fs::write(&hook, "hook-password-0123456789\n").unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let m = Model {
            entitlement_status: 200,
            acl_status: 200,
            git_actions: vec![
                ("Administer".into(), 1),
                ("GenericRead".into(), READ),
                ("GenericContribute".into(), 4),
            ],
            ..Model::default()
        };
        let s = Self {
            m: Arc::new(Mutex::new(m)),
            log: Arc::default(),
            _dir: dir,
            secret: SecretRef::File(p),
        };
        let _ = hook;
        s.repo(R, P, "repo-a");
        s.repo(R2, P, "repo-b");
        s
    }
    fn short_secret(&self) -> SecretRef {
        let p = self._dir.path().join("short");
        std::fs::write(&p, "short\n").unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        SecretRef::File(p)
    }
    fn hook_secret(&self) -> SecretRef {
        SecretRef::File(self._dir.path().join("hook"))
    }
    fn repo(&self, r: &str, p: &str, name: &str) {
        self.m
            .lock()
            .unwrap()
            .repos
            .insert(r.into(), (p.into(), name.into()));
    }
    fn acl(&self, ns: &str, token: &str, inherit: bool, aces: &[(&str, i64, i64)]) {
        self.m.lock().unwrap().acls.insert(
            (ns.into(), token.to_ascii_lowercase()),
            (
                inherit,
                aces.iter()
                    .map(|(d, a, n)| (d.to_string(), *a, *n))
                    .collect(),
            ),
        );
    }
    fn user(&self, n: u32) {
        let i = Ident {
            id: uid(n),
            desc: udesc(n),
            subject: format!("aad.u{n}"),
            container: false,
            active: true,
            direct: vec![],
        };
        self.m
            .lock()
            .unwrap()
            .idents
            .insert(i.desc.to_ascii_lowercase(), i);
    }
    fn group(&self, n: u32, members: &[String], subject: &str) {
        let i = Ident {
            id: gid(n),
            desc: gdesc(n),
            subject: subject.into(),
            container: true,
            active: true,
            direct: members.to_vec(),
        };
        self.m
            .lock()
            .unwrap()
            .idents
            .insert(i.desc.to_ascii_lowercase(), i);
    }
    fn basic(&self, users: &[u32]) {
        let mut m = self.m.lock().unwrap();
        for u in users {
            m.entitlements.push((
                uid(*u),
                serde_json::json!({"accountLicenseType": "express", "licensingSource": "account",
                    "msdnLicenseType": "none", "status": "active", "licenseDisplayName": "Basic"}),
            ));
        }
    }
    fn transport(&self, origin: &str, prefix: &str) -> Arc<dyn Transport> {
        Arc::new(FakeAdo {
            origin: origin.into(),
            prefix: prefix.into(),
            m: self.m.clone(),
            log: self.log.clone(),
        })
    }
    fn services(&self, edit: impl FnOnce(&mut AdoConfig)) -> AdoHost {
        let mut cfg = AdoConfig::services(ORG);
        edit(&mut cfg);
        let pre = format!("/{ORG}");
        AdoHost::new(
            HostId::new("ado").unwrap(),
            cfg,
            AdoTransports {
                core: self.transport(SERVICES_ORIGIN, &pre),
                login: None,
                imds: None,
                vssps: Some(self.transport(VSSPS_ORIGIN, &pre)),
                vsaex: Some(self.transport(VSAEX_ORIGIN, &pre)),
            },
            self.idents(),
        )
        .unwrap()
    }
    fn server(&self, access: ServerAccess) -> AdoHost {
        let mut cfg = AdoConfig::server(COLLECTION);
        cfg.server_access = access;
        AdoHost::new(
            HostId::new("ado").unwrap(),
            cfg,
            AdoTransports {
                core: self.transport(SERVER_ORIGIN, COLLECTION),
                login: None,
                imds: None,
                vssps: None,
                vsaex: None,
            },
            self.idents(),
        )
        .unwrap()
    }
    fn idents(&self) -> BTreeMap<IdentityId, AdoIdentity> {
        BTreeMap::from([(
            IdentityId("sync".into()),
            AdoIdentity {
                role: IdentityRole::Sync,
                cred: AdoCred::Pat {
                    secret: self.secret.clone(),
                },
            },
        )])
    }
}

fn sync() -> Identity {
    Identity {
        id: IdentityId("sync".into()),
        host: HostId::new("ado").unwrap(),
    }
}

fn snap(h: &AdoHost, r: &str) -> PermSnapshot {
    block_on(h.sync_perms_repo(&sync(), &HostRepoId::new(r).unwrap())).expect("snapshot")
}

fn accounts(s: &PermSnapshot) -> BTreeSet<String> {
    s.grants
        .iter()
        .filter_map(|g| match &g.subject {
            Subject::Account(a) => Some(a.clone()),
            _ => None,
        })
        .collect()
}

fn has_loss(s: &PermSnapshot, l: &str) -> bool {
    s.lossy.contains(&LossReason::Other(l.into()))
}

fn link(h: &AdoHost, users: &[u32]) {
    h.set_links(&users.iter().map(|u| uid(*u)).collect::<Vec<_>>())
        .unwrap();
}

/// Readers (group 1) allowed on the project; the project namespace lets
/// Valid Users (group 9) read; users 1..=4 are Basic.
fn base(s: &Stand) {
    for u in 1..=6 {
        s.user(u);
    }
    s.group(1, &[udesc(1), udesc(2), udesc(5)], "vssgp.g1");
    s.group(
        9,
        &[udesc(1), udesc(2), udesc(3), udesc(4), udesc(5), gdesc(1)],
        "vssgp.g9",
    );
    s.acl(GIT_NS, "repoV2", true, &[]);
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}"),
        true,
        &[(&gdesc(1), READ, 0)],
    );
    s.acl(
        PROJ_NS,
        &format!("$PROJECT:vstfs:///Classification/TeamProject/{P}"),
        true,
        &[(&gdesc(9), 1, 0)],
    );
    s.basic(&[1, 2, 3, 4, 5]);
}

#[test]
fn deny_from_any_group_wins() {
    let s = Stand::new();
    base(&s);
    s.group(2, &[udesc(2)], "vssgp.g2");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        true,
        &[(&gdesc(2), 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2, 3]);
    let sn = snap(&h, R);
    assert_eq!(accounts(&sn), BTreeSet::from([uid(1)]));
    assert!(sn.complete, "{:?}", sn.lossy);
    assert_eq!(sn.visibility, Some(Visibility::Private));
    // The other repo of the project has no Deny: both readers.
    assert_eq!(accounts(&snap(&h, R2)), BTreeSet::from([uid(1), uid(2)]));
    // Unlinked user 5 is a reader but never granted (reaches nobody).
    assert!(!accounts(&snap(&h, R2)).contains(&uid(5)));
}

#[test]
fn inherited_allow_and_broken_inheritance() {
    let s = Stand::new();
    base(&s);
    // Collection-wide allow at the namespace root for user 3.
    s.acl(GIT_NS, "repoV2", true, &[(&udesc(3), READ, 0)]);
    // Repo b stops inheriting: only its own ACEs (user 4) count.
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R2}"),
        false,
        &[(&udesc(4), READ, 0)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2, 3, 4]);
    assert_eq!(
        accounts(&snap(&h, R)),
        BTreeSet::from([uid(1), uid(2), uid(3)])
    );
    assert_eq!(accounts(&snap(&h, R2)), BTreeSet::from([uid(4)]));
}

#[test]
fn group_nesting_beyond_one_level_is_incomplete() {
    let s = Stand::new();
    base(&s);
    // G7 (allowed on repo a) ⊃ G8 ⊃ user 3; the host expands one level.
    s.group(8, &[udesc(3)], "vssgp.g8");
    s.group(7, &[gdesc(8)], "vssgp.g7");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        true,
        &[(&gdesc(7), READ, 0)],
    );
    s.m.lock().unwrap().expand_depth = Some(1);
    let h = s.services(|_| {});
    link(&h, &[1, 3]);
    let sn = snap(&h, R);
    // User 3 is a real member (found by expanding G8 itself), so it may be
    // granted, but the expansion did not close: incomplete, disclosed.
    assert!(accounts(&sn).contains(&uid(3)));
    assert!(!sn.complete);
    assert!(
        sn.lossy.contains(&LossReason::GraphDepth1),
        "{:?}",
        sn.lossy
    );
    let g = block_on(h.expand_group(
        &sync(),
        &HostGroup {
            host: HostId::new("ado").unwrap(),
            group: gdesc(7),
        },
    ))
    .unwrap();
    assert!(!g.complete);
    assert_eq!(g.members, vec![uid(3)]);

    // The same nesting on the Deny side: no account can be proven Allow.
    let s = Stand::new();
    base(&s);
    s.group(8, &[udesc(4)], "vssgp.g8");
    s.group(7, &[gdesc(8)], "vssgp.g7");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        true,
        &[(&gdesc(7), 0, READ)],
    );
    s.m.lock().unwrap().expand_depth = Some(1);
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    let sn = snap(&h, R);
    assert!(accounts(&sn).is_empty(), "{:?}", sn.grants);
    assert!(!sn.complete);
    assert!(has_loss(&sn, LOSS_UNKNOWN_DENY));

    // With a transitive expansion the closure verifies: complete.
    let s = Stand::new();
    base(&s);
    s.group(8, &[udesc(4)], "vssgp.g8");
    s.group(7, &[gdesc(8)], "vssgp.g7");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        true,
        &[(&gdesc(7), 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 4]);
    let sn = snap(&h, R);
    assert_eq!(accounts(&sn), BTreeSet::from([uid(1)]));
    assert!(sn.complete, "{:?}", sn.lossy);
}

#[test]
fn entra_groups_are_membership_incomplete() {
    let s = Stand::new();
    base(&s);
    s.group(20, &[udesc(1)], "aadgp.entra20");
    // Entra group denied on repo a: nobody is granted.
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        true,
        &[(&gdesc(20), 0, READ)],
    );
    // Entra group allowed on repo b: its listed member gets it, lossy.
    s.group(21, &[udesc(3)], "aadgp.entra21");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R2}"),
        true,
        &[(&gdesc(21), READ, 0)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2, 3]);
    let a = snap(&h, R);
    assert!(accounts(&a).is_empty());
    assert!(has_loss(&a, LOSS_UNKNOWN_DENY));
    let b = snap(&h, R2);
    assert_eq!(accounts(&b), BTreeSet::from([uid(1), uid(2), uid(3)]));
    assert!(!b.complete && b.lossy.contains(&LossReason::GraphDepth1));
    // The operator may declare it complete.
    let h = s.services(|c| c.complete_groups = vec![gdesc(20)]);
    link(&h, &[1, 2]);
    let a = snap(&h, R);
    assert_eq!(accounts(&a), BTreeSet::from([uid(2)]));
    assert!(a.complete, "{:?}", a.lossy);
}

#[test]
fn unresolvable_deny_descriptor_fails_closed() {
    let s = Stand::new();
    base(&s);
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        true,
        &[("Microsoft.TeamFoundation.Identity;S-1-9-0-0-404", 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1]);
    let sn = snap(&h, R);
    assert!(accounts(&sn).is_empty());
    assert!(!sn.complete);
}

#[test]
fn branch_read_deny_takes_the_repo_and_unknown_is_unreadable() {
    let s = Stand::new();
    base(&s);
    s.group(2, &[udesc(2)], "vssgp.g2");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}/refs/heads/6d00610069006e00"),
        true,
        &[(&gdesc(2), 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    let sn = snap(&h, R);
    assert_eq!(accounts(&sn), BTreeSet::from([uid(1)]));
    assert!(has_loss(&sn, LOSS_REF_DENY));
    // A Deny for an Entra group on a branch: the repo is unreadable.
    s.group(20, &[udesc(1)], "aadgp.entra20");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}/refs/heads/6d00610069006e00"),
        true,
        &[(&gdesc(20), 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    let e = block_on(h.sync_perms_repo(&sync(), &HostRepoId::new(R).unwrap())).unwrap_err();
    assert_eq!(e.class(), ErrorClass::PermsUnreadable);
    // Branch Allows and write bits never widen anything.
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R2}/refs/heads/6d00"),
        true,
        &[(&udesc(3), READ | 4, 0)],
    );
    link(&h, &[1, 2, 3]);
    h.begin_perm_sweep();
    assert_eq!(accounts(&snap(&h, R2)), BTreeSet::from([uid(1), uid(2)]));
}

#[test]
fn access_level_gate() {
    let s = Stand::new();
    base(&s);
    // User 6 is a reader but a Stakeholder.
    s.group(1, &[udesc(1), udesc(6)], "vssgp.g1");
    s.m.lock().unwrap().entitlements.push((
        uid(6),
        serde_json::json!({"accountLicenseType": "stakeholder", "licensingSource": "account",
            "status": "active"}),
    ));
    let h = s.services(|_| {});
    link(&h, &[1, 6]);
    assert_eq!(accounts(&snap(&h, R)), BTreeSet::from([uid(1)]));
    // Entitlements unreadable: no account grants, disclosed.
    s.m.lock().unwrap().entitlement_status = 403;
    let h = s.services(|_| {});
    link(&h, &[1, 6]);
    let sn = snap(&h, R);
    assert!(accounts(&sn).is_empty());
    assert!(has_loss(&sn, LOSS_ENTITLEMENTS_UNREAD) && !sn.complete);
}

#[test]
fn server_needs_an_access_declaration() {
    let s = Stand::new();
    base(&s);
    s.m.lock()
        .unwrap()
        .project_vis
        .insert(P.into(), "public".into());
    let h = s.server(ServerAccess::Undeclared);
    link(&h, &[1, 2]);
    let sn = snap(&h, R);
    assert!(accounts(&sn).is_empty());
    assert!(sn.grants.iter().any(|g| g.subject == Subject::Anonymous));
    assert!(has_loss(&sn, LOSS_ACCESS_UNDECLARED) && !sn.complete);
    let h = s.server(ServerAccess::OperatorAttestsBasic);
    link(&h, &[1, 2]);
    let sn = snap(&h, R);
    assert_eq!(accounts(&sn), BTreeSet::from([uid(1), uid(2)]));
    assert!(sn.complete, "{:?}", sn.lossy);
    // Stakeholder groups: their members are denied.
    s.group(30, &[udesc(2)], "vssgp.g30");
    let h = s.server(ServerAccess::StakeholderGroups(vec![gdesc(30)]));
    link(&h, &[1, 2]);
    assert_eq!(accounts(&snap(&h, R)), BTreeSet::from([uid(1)]));
    // Server talks to the collection only.
    assert!(s.log.lock().unwrap().iter().all(|l| {
        l.contains(&format!("{SERVER_ORIGIN}{COLLECTION}/")) || !l.contains(SERVER_ORIGIN)
    }));
}

#[test]
fn host_path_deny_removes_and_is_counted() {
    let s = Stand::new();
    base(&s);
    let tok = format!("repov2/{P}/{R}");
    s.acl(GIT_NS, &tok, true, &[]);
    s.m.lock()
        .unwrap()
        .host_override
        .insert((tok, udesc(1).to_ascii_lowercase()), (0, READ));
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    let sn = snap(&h, R);
    assert_eq!(accounts(&sn), BTreeSet::from([uid(2)]));
    assert!(has_loss(&sn, LOSS_DISAGREE));
    assert_eq!(h.eval_disagreements(), 1);
    // An effective Deny inherited from the project token (the repo token
    // has no entry of its own) is found by walking the chain.
    s.m.lock().unwrap().host_override.insert(
        (format!("repov2/{P}"), udesc(2).to_ascii_lowercase()),
        (0, READ),
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    assert_eq!(accounts(&snap(&h, R2)), BTreeSet::from([uid(1)]));
    // N1 answered "includes groups": the host's own-bits answer has no
    // Allow for group members, so nothing is granted (only removes).
    let h = s.services(|c| c.host_effective_includes_groups = true);
    link(&h, &[1, 2]);
    assert!(accounts(&snap(&h, R2)).is_empty());
}

#[test]
fn a_silent_host_path_grants_nothing() {
    let s = Stand::new();
    base(&s);
    s.m.lock().unwrap().host_silent = true;
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    let sn = snap(&h, R);
    assert!(accounts(&sn).is_empty(), "{:?}", sn.grants);
    assert!(has_loss(&sn, LOSS_HOST_SILENT) && !sn.complete);
    assert_eq!(h.eval_disagreements(), 0);
}

#[test]
fn public_projects_grant_anonymous_unless_something_denies() {
    let s = Stand::new();
    base(&s);
    s.m.lock()
        .unwrap()
        .project_vis
        .insert(P.into(), "public".into());
    s.group(2, &[udesc(2)], "vssgp.g2");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R2}"),
        true,
        &[(&gdesc(2), 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1]);
    let a = snap(&h, R);
    assert!(a.grants.iter().any(|g| g.subject == Subject::Anonymous));
    assert_eq!(a.visibility, Some(Visibility::Public));
    let b = snap(&h, R2);
    assert!(!b.grants.iter().any(|g| g.subject == Subject::Anonymous));
    assert!(has_loss(&b, LOSS_PUBLIC_WITH_DENY));
    assert_eq!(accounts(&b), BTreeSet::from([uid(1)]));
}

/// Restricting one repo of a public project by breaking inheritance (no
/// Deny anywhere) must not leave it readable by everyone.
#[test]
fn public_projects_with_broken_inheritance_are_private() {
    let public = |s: &Stand| {
        s.m.lock()
            .unwrap()
            .project_vis
            .insert(P.into(), "public".into());
    };
    let anon = |sn: &PermSnapshot| sn.grants.iter().any(|g| g.subject == Subject::Anonymous);
    // Repo a: inheritance off, only group 2 (CoreTeam, user 2) allowed.
    let s = Stand::new();
    base(&s);
    public(&s);
    s.group(2, &[udesc(2)], "vssgp.g2");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        false,
        &[(&gdesc(2), READ, 0)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    let a = snap(&h, R);
    assert!(!anon(&a), "{:?}", a.grants);
    assert!(has_loss(&a, LOSS_PUBLIC_WITH_DENY));
    assert_eq!(accounts(&a), BTreeSet::from([uid(2)]));
    // Repo b still inherits: public.
    assert!(anon(&snap(&h, R2)));

    // Admins-only: inheritance off, a single Allow for an admin group
    // nobody linked is in.
    let s = Stand::new();
    base(&s);
    public(&s);
    s.group(3, &[], "vssgp.g3");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        false,
        &[(&gdesc(3), READ, 0)],
    );
    let h = s.services(|_| {});
    link(&h, &[1]);
    let a = snap(&h, R);
    assert!(!anon(&a) && accounts(&a).is_empty());
    assert!(has_loss(&a, LOSS_PUBLIC_WITH_DENY));

    // Broken inheritance on the project token: the whole project.
    let s = Stand::new();
    base(&s);
    public(&s);
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}"),
        false,
        &[(&gdesc(1), READ, 0)],
    );
    let h = s.services(|_| {});
    link(&h, &[1]);
    assert!(!anon(&snap(&h, R)));

    // ... and on the project-namespace token (fail closed).
    let s = Stand::new();
    base(&s);
    public(&s);
    s.acl(
        PROJ_NS,
        &format!("$PROJECT:vstfs:///Classification/TeamProject/{P}"),
        false,
        &[(&gdesc(9), 1, 0)],
    );
    let h = s.services(|_| {});
    link(&h, &[1]);
    let a = snap(&h, R);
    assert!(!anon(&a) && has_loss(&a, LOSS_PUBLIC_WITH_DENY));

    // The root `repoV2` ACL has no parent: its flag cuts nothing off.
    let s = Stand::new();
    base(&s);
    public(&s);
    s.acl(GIT_NS, "repoV2", false, &[]);
    let h = s.services(|_| {});
    link(&h, &[1]);
    assert!(anon(&snap(&h, R)));
}

/// An ACL on `repoV2/{P}/{R}/refs` itself is inherited by every branch.
#[test]
fn deny_on_the_refs_node_takes_the_repo() {
    let s = Stand::new();
    base(&s);
    s.group(2, &[udesc(2)], "vssgp.g2");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}/refs"),
        true,
        &[(&gdesc(2), 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1, 2]);
    let sn = snap(&h, R);
    // Only the denied member loses the repo.
    assert_eq!(accounts(&sn), BTreeSet::from([uid(1)]), "{:?}", sn.grants);
    assert!(has_loss(&sn, LOSS_REF_DENY), "{:?}", sn.lossy);
    // Repo b is untouched.
    assert_eq!(accounts(&snap(&h, R2)), BTreeSet::from([uid(1), uid(2)]));
}

/// Services: an Entra group also has a `Microsoft.TeamFoundation.Identity`
/// legacy descriptor; without a `vssgp.` subject descriptor it is not
/// native, so on the Deny side it blocks. Server accepts an empty subject.
#[test]
fn a_group_without_a_subject_descriptor_is_not_native_on_services() {
    let s = Stand::new();
    base(&s);
    // Contractors: no subjectDescriptor, nobody materialized.
    s.group(4, &[], "");
    s.acl(
        GIT_NS,
        &format!("repoV2/{P}/{R}"),
        true,
        &[(&gdesc(4), 0, READ)],
    );
    let h = s.services(|_| {});
    link(&h, &[1]);
    let sn = snap(&h, R);
    assert!(accounts(&sn).is_empty(), "{:?}", sn.grants);
    assert!(has_loss(&sn, LOSS_UNKNOWN_DENY), "{:?}", sn.lossy);
    assert!(!sn.complete);

    let h = s.server(ServerAccess::OperatorAttestsBasic);
    link(&h, &[1]);
    let sn = snap(&h, R);
    assert_eq!(accounts(&sn), BTreeSet::from([uid(1)]));
    assert!(!has_loss(&sn, LOSS_UNKNOWN_DENY), "{:?}", sn.lossy);
}

/// `inheritPermissions` missing from an ACL: neither default is safe.
#[test]
fn an_acl_without_inherit_permissions_is_a_protocol_error() {
    let s = Stand::new();
    base(&s);
    s.m.lock().unwrap().omit_inherit = true;
    let h = s.services(|_| {});
    link(&h, &[1]);
    assert!(matches!(
        block_on(h.sync_perms_repo(&sync(), &HostRepoId::new(R).unwrap())),
        Err(HostError::Protocol { .. })
    ));
}

#[test]
fn unreadable_acls_and_bad_namespaces_fail_closed() {
    let s = Stand::new();
    base(&s);
    s.m.lock().unwrap().acl_status = 403;
    let h = s.services(|_| {});
    link(&h, &[1]);
    let e = block_on(h.sync_perms_repo(&sync(), &HostRepoId::new(R).unwrap())).unwrap_err();
    assert_eq!(e.class(), ErrorClass::PermsUnreadable);

    let s = Stand::new();
    base(&s);
    s.m.lock().unwrap().git_actions = vec![("GenericRead".into(), 2), ("GenericRead".into(), 4)];
    let h = s.services(|_| {});
    assert!(matches!(
        block_on(h.sync_perms_repo(&sync(), &HostRepoId::new(R).unwrap())),
        Err(HostError::Protocol { .. })
    ));
}

#[test]
fn links_are_storage_keys_and_unresolved_links_are_disclosed() {
    let s = Stand::new();
    base(&s);
    let h = s.services(|_| {});
    assert!(h.set_links(&["alice".into()]).is_err());
    // Upper-case GUIDs are the same key.
    h.set_links(&[uid(1).to_ascii_uppercase(), uid(77)])
        .unwrap();
    let sn = snap(&h, R);
    assert_eq!(accounts(&sn), BTreeSet::from([uid(1)]));
    assert!(has_loss(&sn, LOSS_LINK_UNRESOLVED));
    // No links at all: nothing granted, but nothing lost either.
    let h = s.services(|_| {});
    let sn = snap(&h, R);
    assert!(sn.grants.is_empty() && sn.complete);
}

#[test]
fn identities_and_entitlements_use_their_own_origins() {
    let s = Stand::new();
    base(&s);
    let h = s.services(|_| {});
    link(&h, &[1]);
    snap(&h, R);
    let log = s.log.lock().unwrap().clone();
    assert!(
        log.iter()
            .any(|l| l.starts_with(&format!("GET {VSSPS_ORIGIN}/{ORG}/_apis/identities?")))
    );
    assert!(
        log.iter()
            .any(|l| l.starts_with(&format!("GET {VSAEX_ORIGIN}/{ORG}/_apis/userentitlements?")))
    );
    assert!(
        !log.iter()
            .any(|l| l.contains("identities") && l.contains(&format!("{SERVICES_ORIGIN}/")))
    );
    // Cached for the sweep: a second repo reads no project ACL again.
    let n = log.len();
    snap(&h, R2);
    let after = s.log.lock().unwrap().clone();
    assert!(
        after[n..].iter().all(|l| !l.contains("accesscontrollists")),
        "{:?}",
        &after[n..]
    );
}

// ---- hooks -------------------------------------------------------------

fn target(s: &Stand, url: &str) -> ReceiverTarget {
    ReceiverTarget {
        url: url.into(),
        secret: Some(s.hook_secret()),
    }
}

const RECV: &str = "https://lf.example.test/hooks/ado/AbCdEfGh0123456789";

#[test]
fn subscribe_creates_one_per_event_with_basic_auth_only() {
    let s = Stand::new();
    let h = s.services(|_| {});
    let sub =
        block_on(h.subscribe(&sync(), &SubScope::Project(P.into()), &target(&s, RECV))).unwrap();
    assert_eq!(sub.id, record_id(P));
    let bodies = s.m.lock().unwrap().sub_bodies.clone();
    assert_eq!(bodies.len(), 5);
    for b in &bodies {
        assert_eq!(b["consumerId"], "webHooks");
        assert_eq!(b["resourceVersion"], "1.0");
        assert_eq!(b["publisherInputs"]["projectId"], P);
        assert_eq!(b["consumerInputs"]["basicAuthUsername"], "lf-AbCdEfGh");
        assert_eq!(
            b["consumerInputs"]["basicAuthPassword"],
            "hook-password-0123456789"
        );
        assert_eq!(b["consumerInputs"]["resourceDetailsToSend"], "minimal");
        assert!(b["consumerInputs"].get("httpHeaders").is_none());
    }
    assert_eq!(
        block_on(h.subscription_health(&sync(), &sub)).unwrap(),
        SubHealth::Healthy
    );
    // PR events when a policy needs them: the old record is now Missing.
    let h2 = s.services(|c| c.pr_events = true);
    assert_eq!(
        block_on(h2.subscription_health(&sync(), &sub)).unwrap(),
        SubHealth::Missing
    );

    // Refusals: http receiver, missing secret, short secret, non-project.
    for (url, secret) in [
        (
            "http://lf.example.test/hooks/ado/AbCdEfGh0123",
            Some(s.hook_secret()),
        ),
        (RECV, None),
        (RECV, Some(s.short_secret())),
        (
            "https://u:p@lf.example.test/hooks/ado/AbCdEfGh0123",
            Some(s.hook_secret()),
        ),
    ] {
        let t = ReceiverTarget {
            url: url.into(),
            secret,
        };
        let before = s.m.lock().unwrap().sub_bodies.len();
        assert!(block_on(h.subscribe(&sync(), &SubScope::Project(P.into()), &t)).is_err());
        assert_eq!(s.m.lock().unwrap().sub_bodies.len(), before);
    }
    assert!(block_on(h.subscribe(&sync(), &SubScope::System, &target(&s, RECV))).is_err());
}

#[test]
fn enabled_hooks_require_recent_success_for_each_event_and_disclose_delivery_gaps() {
    let s = Stand::new();
    let h = s.services(|_| {});
    let sub =
        block_on(h.subscribe(&sync(), &SubScope::Project(P.into()), &target(&s, RECV))).unwrap();
    let health = || block_on(h.subscription_health(&sync(), &sub)).unwrap();
    assert_eq!(health(), SubHealth::Healthy);
    let id = s.m.lock().unwrap().subs.keys().next().unwrap().clone();
    for results in [
        vec![],
        vec![("pending", 2)],
        vec![("filtered", 1)],
        vec![("succeeded", 0)],
        vec![("succeeded", 5), ("failed", 1)],
    ] {
        s.m.lock()
            .unwrap()
            .delivery_results
            .insert(id.clone(), results);
        assert!(matches!(health(), SubHealth::Degraded(_)));
    }
    let mut tracker = HookTracker::default();
    s.m.lock()
        .unwrap()
        .delivery_results
        .insert(id.clone(), vec![]);
    assert_eq!(tracker.observe(&sub.id, &health()), HookAction::Rescan);
    assert_eq!(tracker.observe(&sub.id, &health()), HookAction::None);
    s.m.lock()
        .unwrap()
        .delivery_results
        .insert(id.clone(), vec![("failed", 1), ("succeeded", 2)]);
    assert_eq!(tracker.observe(&sub.id, &health()), HookAction::Rescan);
    assert_eq!(tracker.observe(&sub.id, &health()), HookAction::Rescan);
    s.m.lock().unwrap().delivery_results.remove(&id);
    assert_eq!(health(), SubHealth::Healthy);
    // The query endpoint can fail independently of the subscription read.
    s.m.lock().unwrap().history_response = Some(status(404));
    assert!(block_on(h.subscription_health(&sync(), &sub)).is_err());
    s.m.lock().unwrap().history_response = Some(ok(serde_json::json!({})));
    assert!(block_on(h.subscription_health(&sync(), &sub)).is_err());
    s.m.lock().unwrap().history_response = Some(ok(serde_json::json!({"summary":[]})));
    assert!(matches!(health(), SubHealth::Degraded(_)));
}

#[test]
fn probation_still_observes_new_delivery_failures_on_enabled_siblings() {
    let s = Stand::new();
    let h = s.services(|_| {});
    let sub =
        block_on(h.subscribe(&sync(), &SubScope::Project(P.into()), &target(&s, RECV))).unwrap();
    let mut tracker = HookTracker::default();
    let health = || block_on(h.subscription_health(&sync(), &sub)).unwrap();
    let sibling = {
        let mut m = s.m.lock().unwrap();
        let mut ids = m.subs.keys().cloned();
        let probation = ids.next().unwrap();
        let sibling = ids.next().unwrap();
        m.subs.get_mut(&probation).unwrap().1 = "onProbation".into();
        sibling
    };
    let initial = health();
    assert_eq!(initial, SubHealth::Degraded("probation".into()));
    assert_eq!(tracker.observe(&sub.id, &initial), HookAction::Rescan);
    s.m.lock()
        .unwrap()
        .delivery_results
        .insert(sibling, vec![("failed", 1)]);
    let changed = health();
    assert_eq!(changed, SubHealth::Degraded("delivery failed".into()));
    assert_eq!(tracker.observe(&sub.id, &changed), HookAction::Rescan);
}

#[test]
fn hook_status_and_delete_use_shared_response_classification() {
    use lanternfish_scm::error::BucketId;
    use std::time::Duration;
    let s = Stand::new();
    let h = s.services(|_| {});
    let sub =
        block_on(h.subscribe(&sync(), &SubScope::Project(P.into()), &target(&s, RECV))).unwrap();
    let health = || block_on(h.subscription_health(&sync(), &sub));
    let delete = || block_on(h.unsubscribe(&sync(), &sub));
    for (code, class) in [(429, ErrorClass::Throttled), (503, ErrorClass::Transient)] {
        let mut r = status(code);
        r.headers.push(("retry-after".into(), "17".into()));
        s.m.lock().unwrap().hook_response = Some(r);
        let assert_throttle = || {
            assert!(
                h.drain_throttle()
                    .contains(&(BucketId("tstu".into()), Some(Duration::from_secs(17))))
            )
        };
        assert_eq!(health().unwrap_err().class(), class);
        assert_throttle();
        assert_eq!(delete().unwrap_err().class(), class);
        assert_throttle();
    }
    let mut html = status(200);
    html.body = b"<html>sign in</html>".to_vec();
    s.m.lock().unwrap().hook_response = Some(html);
    assert_eq!(health().unwrap_err().class(), ErrorClass::CredentialFailure);
    assert_eq!(delete().unwrap_err().class(), ErrorClass::CredentialFailure);
    for code in [401, 403] {
        s.m.lock().unwrap().hook_response = Some(status(code));
        assert_eq!(health().unwrap(), SubHealth::Unmanaged);
        assert!(delete().is_err());
    }
    s.m.lock().unwrap().hook_response = Some(status(404));
    assert_eq!(health().unwrap(), SubHealth::Missing);
    assert!(delete().is_ok());
}

#[test]
fn partial_subscribe_failure_deletes_what_it_created() {
    let s = Stand::new();
    s.m.lock().unwrap().fail_post_after = Some(2);
    let h = s.services(|_| {});
    assert!(
        block_on(h.subscribe(&sync(), &SubScope::Project(P.into()), &target(&s, RECV))).is_err()
    );
    assert!(s.m.lock().unwrap().subs.is_empty());
}

#[test]
fn health_sequence_drives_recreate_and_rescan() {
    let s = Stand::new();
    let h = s.services(|_| {});
    // A listing so the rescan knows the project's repos.
    s.m.lock().unwrap().repos.clear();
    let sub =
        block_on(h.subscribe(&sync(), &SubScope::Project(P.into()), &target(&s, RECV))).unwrap();
    let mut tr = HookTracker::default();
    let health = || block_on(h.subscription_health(&sync(), &sub)).unwrap();
    assert_eq!(tr.observe(&sub.id, &health()), HookAction::Rescan);
    let first = s.m.lock().unwrap().subs.keys().next().cloned().unwrap();
    s.m.lock().unwrap().subs.get_mut(&first).unwrap().1 = "onProbation".into();
    let hp = health();
    assert_eq!(hp, SubHealth::Degraded("probation".into()));
    assert_eq!(tr.observe(&sub.id, &hp), HookAction::Rescan);
    s.m.lock().unwrap().subs.get_mut(&first).unwrap().1 = "disabledBySystem".into();
    let hd = health();
    assert_eq!(hd, SubHealth::Disabled { by_host: true });
    assert_eq!(tr.observe(&sub.id, &hd), HookAction::RecreateAndRescan);
    let (sub2, hints) = block_on(h.recreate(&sync(), &sub, &target(&s, RECV))).unwrap();
    assert!(!hints.is_empty());
    assert_eq!(
        s.m.lock().unwrap().subs.len(),
        5,
        "old ids deleted, new ones made"
    );
    let h2 = block_on(h.subscription_health(&sync(), &sub2)).unwrap();
    assert_eq!(h2, SubHealth::Healthy);
    assert_eq!(tr.observe(&sub.id, &h2), HookAction::Rescan);
    // Deleted on the host: Missing.
    s.m.lock().unwrap().subs.clear();
    assert_eq!(
        block_on(h.subscription_health(&sync(), &sub2)).unwrap(),
        SubHealth::Missing
    );
}

#[test]
fn parse_hint_reads_ids_only() {
    let s = Stand::new();
    let h = s.services(|_| {});
    let rec = record_id(P);
    let d = |body: serde_json::Value, truncated: bool| Delivery {
        subscription: rec.clone(),
        headers: vec![],
        body_prefix: serde_json::to_vec(&body).unwrap(),
        truncated,
    };
    let repo = HostRepoId::new(R).unwrap();
    let push = serde_json::json!({"eventType": "git.push", "subscriptionId": "x",
        "resource": {"repository": {"id": R.to_ascii_uppercase(), "project": {"id": P}},
            "refUpdates": [{"name": "refs/heads/main", "newObjectId": "0000000000000000000000000000000000000000"}]}});
    assert_eq!(
        h.parse_hint(&d(push.clone(), false)),
        vec![Hint::Refs { repo: repo.clone() }]
    );
    let created = serde_json::json!({"eventType": "git.repo.created",
        "resource": {"repository": {"id": R}}, "resourceContainers": {"project": {"id": P}}});
    assert_eq!(
        h.parse_hint(&d(created, false)),
        vec![Hint::RepoLifecycle { repo: repo.clone() }]
    );
    let pr = serde_json::json!({"eventType": "git.pullrequest.updated",
        "resource": {"repository": {"id": R, "project": {"id": P}}}});
    assert_eq!(h.parse_hint(&d(pr, false)), vec![Hint::Refs { repo }]);
    // Another project's event is dropped and counted.
    let other = serde_json::json!({"eventType": "git.push",
        "resource": {"repository": {"id": R, "project": {"id": P2}}}});
    assert!(h.parse_hint(&d(other, false)).is_empty());
    assert_eq!(h.cross_project_events(), 1);
    // No repo id, unknown event, truncated or garbage: the whole project.
    let whole = vec![Hint::Unparsed {
        subscription: rec.clone(),
    }];
    assert_eq!(
        h.parse_hint(&d(serde_json::json!({"eventType": "git.push"}), false)),
        whole
    );
    assert_eq!(
        h.parse_hint(&d(
            serde_json::json!({"eventType": "build.complete", "resource": {"repository": {"id": R}}}),
            false
        )),
        whole
    );
    assert_eq!(h.parse_hint(&d(push, true)), whole);
    let mut g = d(serde_json::json!({}), false);
    g.body_prefix = b"not json".to_vec();
    assert_eq!(h.parse_hint(&g), whole);
}

/// F1 (perm-freshness): a snapshot that takes the project's visibility
/// from the cached project listing is no fresher than that listing. A
/// later flip to private is not seen by it, so its `as_of` (what D4 ages
/// an `Anonymous` grant by) must not be the snapshot's own start.
#[test]
fn a_cached_project_visibility_dates_the_snapshot() {
    let s = Stand::new();
    base(&s);
    s.m.lock()
        .unwrap()
        .project_vis
        .insert(P.into(), "public".into());
    let h = s.services(|_| {});
    link(&h, &[1]);
    let listed_at = lanternfish_scm::model::UnixMillis::now();
    let mut page = None;
    loop {
        let p = block_on(h.list_repos(&sync(), page)).expect("listing");
        page = p.next;
        if page.is_none() {
            break;
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    // The project goes private after the listing; no listing since.
    s.m.lock()
        .unwrap()
        .project_vis
        .insert(P.into(), "private".into());
    let sn = snap(&h, R);
    assert!(
        sn.grants.iter().any(|g| g.subject == Subject::Anonymous),
        "the cached listing still says public"
    );
    assert!(
        sn.as_of.0 <= listed_at.0 + 10,
        "as_of {} is later than the listing that read the visibility ({})",
        sn.as_of.0,
        listed_at.0
    );
}

//! Azure DevOps connections → `kind = "ado_services"` / `"ado_server"`, one
//! host per organisation or collection (design `sb-import.md` §5.7).

use std::collections::BTreeSet;

use lanternfish_scm::hosts::ado::SERVICES_ORIGIN;
use lanternfish_scm::hosts::ado::wire::{valid_collection_path, valid_name, valid_org};

use super::glob::{PGlob, Pat, Under};
use super::walk::Node;
use super::{Cred, Cx, Draft, EMPTY_SELECTION, ExclSrc, Revs, glob, https_url, revisions, token};

const KEYS: &[&str] = &[
    "type",
    "deploymentType",
    "url",
    "token",
    "managedIdentity",
    "useTfsPath",
    "orgs",
    "projects",
    "repos",
    "exclude",
    "revisions",
    "enforcePermissions",
    "enforcePermissionsForPublicRepos",
];
const EXCLUDE: &[&str] = &["disabled", "repos", "projects", "size"];

const SERVICES_NEED: &str = "an organization-scoped PAT (cred_kind scoped_pat) with the scopes of \
     the operator guide 2.2; more than the source's Code (Read)";
const SERVER_NEED: &str = "a PAT of an account that can read every project and its permissions \
     (operator guide 2.2); more than the source's Code (Read)";

/// A project or repo name that may become a glob segment: `valid_name`
/// and no glob metacharacter (§5.1.1).
fn name_ok(s: &str) -> bool {
    valid_name(s) && !s.contains(['*', '?', '[', ']', '{', '}'])
}

struct Org {
    /// The configured spelling.
    name: String,
    /// `orgs[]` named it: every project and repo.
    all: bool,
    sel: Vec<PGlob>,
    excl: BTreeSet<PGlob>,
    excl_src: Vec<ExclSrc>,
}

/// One `exclude.repos` (`depth` 2) or `exclude.projects` (`depth` 1)
/// pattern, translated onto every org host (§5.7): the source matches
/// `project/repo` or the project name, with no organization or hostname
/// (v5.1.16), so the pattern applies to every organization. The pattern
/// always ends in exactly one item, and never in silence.
fn exclude_one(cx: &mut Cx<'_>, orgs: &mut [Org], p: &str, s: &str, depth: usize) {
    // Past the overall bound (§3.1) no further work is done: `plan` fails.
    if !cx.charge(0) {
        return;
    }
    let pat = match Pat::check(s) {
        Ok(pat) => pat,
        Err(why) => {
            cx.refuse(p, super::grammar_refusal(why));
            return;
        }
    };
    let t = if depth == 1 {
        super::ado_project_target()
    } else {
        super::target("ado_services")
    };
    let globs = match glob::exclusion(&pat, &t) {
        Ok(g) => g,
        Err(why) => {
            cx.refuse(
                p,
                format!(
                    "an exclusion pattern cannot be covered by a policy glob ({why}); dropping it \
                     would index what the source excluded"
                ),
            );
            return;
        }
    };
    if globs.is_empty() {
        cx.not_tr(p, super::EXCL_DEAD);
        return;
    }
    if orgs.is_empty() {
        cx.not_tr(
            p,
            "no effect: the connection selects nothing lanternfish can express, so this \
             exclusion has nothing to apply to",
        );
        return;
    }
    // The overall bound (§3.1), before the fan-out: the globs once per
    // organization. Over it, stop; `plan` fails the import (nothing is
    // written).
    if !cx.charge(orgs.len().saturating_mul(globs.len())) {
        return;
    }
    let reasons = glob::inexact_reasons(&pat, &t);
    cx.differs(p, super::excl_text(&reasons));
    let item = cx.items.len() - 1;
    for o in orgs.iter_mut() {
        o.excl.extend(globs.iter().cloned());
        o.excl_src.push(ExclSrc {
            item,
            globs: globs.clone(),
            written: vec![pat.clone()],
            fold: t.ignore_case,
            unit: Some(depth),
            unknown_key: false,
            reasons: reasons.clone(),
        });
    }
}

pub(super) fn map<'a>(cx: &mut Cx<'a>, n: &Node<'a>) -> Vec<Draft> {
    cx.unknown(n, KEYS);
    let server = match n.get("deploymentType").map(|t| (t.str(), t.ptr.clone())) {
        Some((Some("cloud"), _)) => false,
        Some((Some("server"), _)) => true,
        Some((_, p)) => {
            cx.refuse(&p, "deploymentType must be \"cloud\" or \"server\"");
            return Vec::new();
        }
        None => {
            cx.refuse(&cx.ptr.clone(), "deploymentType is required");
            return Vec::new();
        }
    };
    let tfs = cx.flag(n.get("useTfsPath"));
    // Services: https://dev.azure.com; Server: the origin plus any path.
    let (origin, base_path) = match (server, n.get("url")) {
        (false, None) => (SERVICES_ORIGIN.to_string(), String::new()),
        (false, Some(u)) => {
            let Some(url) = https_url(cx, &u, false) else {
                return Vec::new();
            };
            if url.origin != SERVICES_ORIGIN {
                cx.refuse(
                    &u.ptr,
                    "Azure DevOps Services lives at https://dev.azure.com",
                );
                return Vec::new();
            }
            (url.origin.clone(), String::new())
        }
        (true, None) => {
            cx.refuse(&cx.ptr.clone(), "url is required for Azure DevOps Server");
            return Vec::new();
        }
        (true, Some(u)) => {
            let Some(url) = https_url(cx, &u, true) else {
                return Vec::new();
            };
            cx.ok(
                &u.ptr,
                format!("Azure DevOps Server {} -> base_url origin", url.origin),
            );
            (url.origin.clone(), url.path.clone())
        }
    };
    let collection_path =
        |c: &str| -> String { format!("{base_path}{}/{c}", if tfs { "/tfs" } else { "" }) };
    let org_ok = |o: &str| -> bool {
        if server {
            valid_collection_path(&collection_path(o)) && !o.contains('/')
        } else {
            valid_org(o)
        }
    };
    let mut spellings: Vec<String> = Vec::new();
    let mut orgs: Vec<Org> = Vec::new();
    let mut wider_at = None;
    fn slot<'o>(orgs: &'o mut Vec<Org>, spellings: &mut Vec<String>, o: &str) -> &'o mut Org {
        let name = super::group(spellings, o);
        if let Some(i) = orgs.iter().position(|x| x.name == name) {
            return &mut orgs[i];
        }
        orgs.push(Org {
            name,
            all: false,
            sel: Vec::new(),
            excl: BTreeSet::new(),
            excl_src: Vec::new(),
        });
        orgs.last_mut().expect("pushed")
    }
    let bad_org = if server {
        "collection name not valid for lanternfish; its repositories are not indexed"
    } else {
        "organization name not valid for lanternfish (letters, digits and inner -, at most 50); \
         its repositories are not indexed"
    };
    for (p, s) in cx.strs(n.get("orgs")) {
        if !org_ok(s) {
            cx.fneg(&p, bad_org);
            continue;
        }
        slot(&mut orgs, &mut spellings, s).all = true;
        wider_at.get_or_insert(p.clone());
        cx.ok(&p, format!("organization {s} -> one host, every project"));
    }
    for (p, s) in cx.strs(n.get("projects")) {
        let Some((o, pr)) = s.split_once('/') else {
            cx.fneg(&p, "project not in the org/project form; it is not indexed");
            continue;
        };
        if !org_ok(o) {
            cx.fneg(&p, bad_org);
            continue;
        }
        let g = name_ok(pr).then(|| PGlob::under(pr, Under::One)).flatten();
        let Some(g) = g else {
            cx.fneg(
                &p,
                "project name not valid for lanternfish; it is not indexed",
            );
            continue;
        };
        slot(&mut orgs, &mut spellings, o).sel.push(g);
        wider_at.get_or_insert(p.clone());
        cx.ok(&p, "project -> selected");
    }
    for (p, s) in cx.strs(n.get("repos")) {
        let parts: Vec<&str> = s.splitn(3, '/').collect();
        let [o, pr, r] = parts[..] else {
            cx.fneg(
                &p,
                "repository not in the org/project/repo form; it is not indexed",
            );
            continue;
        };
        if !org_ok(o) {
            cx.fneg(&p, bad_org);
            continue;
        }
        let g = (name_ok(pr) && name_ok(r))
            .then(|| PGlob::name(&format!("{pr}/{r}")))
            .flatten();
        let Some(g) = g else {
            cx.fneg(
                &p,
                "project or repository name not valid for lanternfish; it is not indexed",
            );
            continue;
        };
        slot(&mut orgs, &mut spellings, o).sel.push(g);
        cx.ok(&p, "repository -> selected");
    }
    if let Some(m) = n.get("managedIdentity") {
        cx.differs(
            &m.ptr,
            "managed identity is not wired in the daemon; create an organization-scoped PAT",
        );
    }
    if let Some(e) = cx.sub(n.get("exclude"), EXCLUDE) {
        if cx.flag(e.get("disabled")) {
            cx.ok(
                &format!("{}/disabled", e.ptr),
                "disabled repositories excluded: lanternfish never indexes them",
            );
        } else {
            cx.fneg(
                &cx.ptr.clone(),
                "disabled repositories are never indexed by lanternfish",
            );
        }
        if let Some(s) = e.get("size") {
            cx.refuse(
                &s.ptr,
                "exclude.size has no lanternfish equivalent; dropping it would index what the \
                 source excluded",
            );
        }
        // Patterns: repos are matched against `project/repo`, projects
        // against the project name (v5.1.16); a pattern with an
        // organization or hostname part is dead. Every pattern ends in
        // exactly one item.
        let mut pats: Vec<(String, &str, usize)> = Vec::new();
        for (p, s) in cx.strs(e.get("repos")) {
            pats.push((p, s, 2));
        }
        for (p, s) in cx.strs(e.get("projects")) {
            pats.push((p, s, 1));
        }
        for (p, s, depth) in &pats {
            exclude_one(cx, &mut orgs, p, s, *depth);
        }
    } else {
        cx.fneg(
            &cx.ptr.clone(),
            "disabled repositories are never indexed by lanternfish",
        );
    }
    if orgs.is_empty() {
        cx.refuse(&cx.ptr.clone(), EMPTY_SELECTION);
        return Vec::new();
    }
    if let Some(p) = wider_at {
        cx.wider(&p);
    }
    let (desc, ptr) = token(cx, n.get("token"));
    let desc = if n.get("managedIdentity").is_some() && n.get("token").is_none() {
        "managed identity".to_string()
    } else {
        desc
    };
    if server {
        cx.differs(
            &cx.ptr.clone(),
            "ado.server_access_levels is left undeclared: no account grants are made until it is \
             declared (reference config, [host.ado])",
        );
    }
    let host_kind = if server {
        lanternfish_scm::caps::HostKind::AdoServer
    } else {
        lanternfish_scm::caps::HostKind::AdoServices
    };
    let revs: Revs = revisions(cx, n.get("revisions"), host_kind);
    orgs.into_iter()
        .map(|o| {
            let base_url = if server {
                format!("{origin}{}", collection_path(&o.name))
            } else {
                format!("{origin}/{}", o.name)
            };
            let mut d = Draft::new(
                format!("{}-{}", cx.label, o.name),
                if server { "ado_server" } else { "ado_services" },
                base_url,
            );
            d.sel = (!o.all).then_some(o.sel);
            d.excl = o.excl.into_iter().collect();
            d.excl_src = o.excl_src;
            d.cred = Some(Cred {
                cred_kind: if server { "pat" } else { "scoped_pat" }.into(),
                username: None,
                scopes: Vec::new(),
                need_text: if server { SERVER_NEED } else { SERVICES_NEED },
                desc: desc.clone(),
                ptr: ptr.clone(),
            });
            d.revs = revs.clone();
            d
        })
        .collect()
}

//! GitHub connections → `kind = "github"` (design `sb-import.md` §5.2).

use std::collections::BTreeSet;

use lanternfish_scm::hosts::github::wire::{valid_org_login, valid_repo_name};

use super::glob::{PGlob, Under};
use super::walk::Node;
use super::{
    Cred, Cx, Draft, EMPTY_SELECTION, FORKS_REFUSED, GhDraft, TOPICS_REFUSED, app_id_ok,
    exclusions, group, https_url, revisions, token,
};
use crate::github::API_GITHUB_COM;

const KEYS: &[&str] = &[
    "type",
    "url",
    "token",
    "users",
    "orgs",
    "repos",
    "topics",
    "exclude",
    "revisions",
    "enforcePermissions",
    "enforcePermissionsForPublicRepos",
];
const EXCLUDE: &[&str] = &["forks", "archived", "private", "repos", "topics", "size"];

const NEED_TEXT: &str = "an organisation owner's token, or better a GitHub App installed on all \
     repositories with Members read (operator guide 2.2.1)";
const APP_NEED_TEXT: &str = "the App's private key; lanternfish needs the App installed on all \
     repositories with Members read (the source documented Contents, Metadata, Members and Email)";

pub(super) fn map<'a>(cx: &mut Cx<'a>, n: &Node<'a>) -> Vec<Draft> {
    cx.unknown(n, KEYS);
    let (base_url, server, hosts) = match n.get("url") {
        None => (
            API_GITHUB_COM.to_string(),
            false,
            vec!["github.com".to_string()],
        ),
        Some(u) => {
            let Some(url) = https_url(cx, &u, false) else {
                return Vec::new();
            };
            let host = url.hostname();
            if url.origin == "https://github.com" {
                cx.ok(&u.ptr, "GitHub.com -> base_url = https://api.github.com");
                (API_GITHUB_COM.to_string(), false, url.hosts())
            } else if host.ends_with(".ghe.com") {
                cx.refuse(
                    &u.ptr,
                    "GHE.com tenants are refused in this build: their API hostname is not \
                     confirmed (OD19)",
                );
                return Vec::new();
            } else if host == "api.github.com"
                || host.ends_with(".github.com")
                || host == "www.github.com"
            {
                cx.refuse(
                    &u.ptr,
                    "give the web origin https://github.com, not another GitHub hostname",
                );
                return Vec::new();
            } else {
                cx.ok(
                    &u.ptr,
                    format!(
                        "GitHub Enterprise Server {} -> base_url, deployment = \"server\"",
                        url.origin
                    ),
                );
                cx.differs(
                    &u.ptr,
                    "public repositories are sign-in only (anonymous_public unset); set it after \
                     reading operator guide 2.2.1 if the instance is not in private mode",
                );
                (url.origin.clone(), true, url.hosts())
            }
        }
    };
    let user_owners: BTreeSet<String> = cx
        .answers
        .map(|a| {
            a.user_owners
                .iter()
                .map(|u| u.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let mut orgs: Vec<String> = Vec::new();
    let mut sel: Vec<PGlob> = Vec::new();
    let mut from_orgs = None;
    for (p, s) in cx.strs(n.get("orgs")) {
        if !valid_org_login(s) {
            cx.fneg(
                &p,
                "organisation login not valid for lanternfish (letters, digits and inner -, at \
                 most 39); its repositories are not indexed",
            );
            continue;
        }
        let org = group(&mut orgs, s);
        let Some(g) = PGlob::under(&org, Under::One) else {
            cx.fneg(&p, super::NAME_REFUSED);
            continue;
        };
        sel.push(g);
        from_orgs.get_or_insert(p.clone());
        cx.ok(
            &p,
            format!("organisation {s} -> [[host.github.org]] login {org}"),
        );
    }
    for (p, s) in cx.strs(n.get("repos")) {
        let parts = s.split_once('/');
        let Some((o, r)) = parts.filter(|(o, r)| valid_org_login(o) && valid_repo_name(r)) else {
            cx.fneg(
                &p,
                "repository not in the owner/name form lanternfish accepts; it is not indexed",
            );
            continue;
        };
        if user_owners.contains(&o.to_ascii_lowercase()) {
            cx.fneg(
                &p,
                format!(
                    "repository {o}/{r} is owned by a user account; the GitHub adapter reads \
                     organisations only, so it is not indexed"
                ),
            );
            continue;
        }
        let org = group(&mut orgs, o);
        let Some(g) = PGlob::name(&format!("{org}/{r}")) else {
            cx.fneg(&p, super::NAME_REFUSED);
            continue;
        };
        sel.push(g);
        cx.ok(&p, format!("repository {org}/{r} -> selected"));
    }
    for (p, s) in cx.strs(n.get("users")) {
        let who = if valid_org_login(s) { s } else { "(not shown)" };
        cx.fneg(
            &p,
            format!(
                "repositories owned by user {who} are not indexed: the GitHub adapter reads \
                 organisations only"
            ),
        );
    }
    if !cx.strs(n.get("topics")).is_empty() {
        cx.refuse(&format!("{}/topics", cx.ptr), TOPICS_REFUSED);
    }
    let mut d = Draft::new(cx.label.to_ascii_lowercase(), "github", base_url);
    if let Some(e) = cx.sub(n.get("exclude"), EXCLUDE) {
        if cx.flag(e.get("forks")) {
            cx.refuse(&format!("{}/forks", e.ptr), FORKS_REFUSED);
        }
        if cx.flag(e.get("archived")) {
            d.archived_excl = true;
            cx.ok(
                &format!("{}/archived", e.ptr),
                "archived repositories excluded -> match.archived = false",
            );
        }
        if cx.flag(e.get("private")) {
            cx.refuse(
                &format!("{}/private", e.ptr),
                "exclude.private has no lanternfish equivalent; dropping it would index private \
                 repositories the source excluded",
            );
        }
        if !cx.strs(e.get("topics")).is_empty() {
            cx.refuse(&format!("{}/topics", e.ptr), TOPICS_REFUSED);
        }
        if let Some(s) = e.get("size") {
            cx.refuse(
                &s.ptr,
                "exclude.size has no lanternfish equivalent; dropping it would index what the \
                 source excluded",
            );
        }
        let pats = cx.strs(e.get("repos"));
        exclusions(cx, &pats, &super::target(d.kind), &mut d);
    }
    if sel.is_empty() {
        cx.refuse(&cx.ptr.clone(), EMPTY_SELECTION);
        return Vec::new();
    }
    if let Some(p) = from_orgs {
        cx.wider(&p);
    }
    let answers = cx.answers;
    let mut gh_orgs = Vec::new();
    let mut ids = BTreeSet::new();
    for o in &orgs {
        let id = answers.and_then(|a| {
            a.orgs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(o))
                .map(|(_, v)| *v)
        });
        match id {
            Some(id) if id > 0 && ids.insert(id) => gh_orgs.push((o.clone(), id)),
            Some(_) => cx.need(
                format!("orgs.{o}"),
                "the organisation's numeric id must be positive and unique",
            ),
            None => cx.need(
                format!("orgs.{o}"),
                "the organisation's numeric id: GET /orgs/<login> on the GitHub API",
            ),
        }
    }
    // Credential: a matching apps[] entry, else the token with the
    // answered (or default) kind.
    let app_host = hosts.last().cloned().unwrap_or_default();
    let app = cx
        .apps
        .iter()
        .position(|a| a.host.as_deref() == Some(app_host.as_str()) && a.id.is_some());
    let (cred, app_id) = if let Some(i) = app {
        cx.apps_used.insert(i);
        let apps = cx.apps;
        let a = &apps[i];
        cx.ok(
            &a.ptr,
            "GitHub App -> sync_identity cred_kind = github_app, github.app_id",
        );
        if n.get("token").is_some() {
            let _ = token(cx, n.get("token"));
            cx.not_tr(
                &format!("{}/token", cx.ptr),
                "the connection token is not used: the GitHub App is",
            );
        }
        let cred = Cred {
            cred_kind: "github_app".into(),
            username: None,
            scopes: Vec::new(),
            need_text: APP_NEED_TEXT,
            desc: a.key_desc.clone(),
            ptr: a.key_ptr.clone(),
        };
        (cred, a.id.clone())
    } else {
        let (desc, ptr) = token(cx, n.get("token"));
        let kind = answers
            .and_then(|a| a.cred_kind.clone())
            .unwrap_or_else(|| "pat".into());
        let mut app_id = None;
        match kind.as_str() {
            "pat" | "fine_grained_pat" => {}
            "github_app" => match answers.and_then(|a| a.app_id.clone()) {
                Some(a) if app_id_ok(&a) => app_id = Some(a),
                _ => cx.need(
                    "app_id".into(),
                    "the GitHub App's id (no apps[] entry names this host)",
                ),
            },
            _ => cx.need(
                "cred_kind".into(),
                "one of pat, fine_grained_pat or github_app",
            ),
        }
        if kind == "fine_grained_pat" && orgs.len() > 1 {
            cx.refuse(
                &cx.ptr.clone(),
                "a fine-grained PAT reads one organisation and this connection names several \
                 (use a GitHub App or a classic PAT)",
            );
        }
        let kind = if matches!(kind.as_str(), "pat" | "fine_grained_pat" | "github_app") {
            kind
        } else {
            "pat".into()
        };
        cx.differs(
            &ptr,
            "lanternfish's sync identity also reads permissions; the source's reader token is \
             usually not enough",
        );
        let cred = Cred {
            cred_kind: kind,
            username: None,
            scopes: Vec::new(),
            need_text: NEED_TEXT,
            desc,
            ptr,
        };
        (cred, app_id)
    };
    d.cred = Some(cred);
    d.github = Some(GhDraft {
        server,
        orgs: gh_orgs,
        app_id,
    });
    d.sel = Some(sel);
    d.revs = revisions(
        cx,
        n.get("revisions"),
        lanternfish_scm::caps::HostKind::GitHub,
    );
    vec![d]
}

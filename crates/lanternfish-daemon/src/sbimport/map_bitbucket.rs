//! Bitbucket connections (design `sb-import.md` §5.6): Cloud →
//! `kind = "bbc"`; Data Center is refused (not in this build).

use lanternfish_scm::hosts::bbcloud::wire::valid_slug;

use super::glob::{PGlob, Pat, Under};
use super::walk::Node;
use super::{
    Cred, Cx, Draft, EMPTY_SELECTION, ExclSrc, NAME_REFUSED, glob, group, revisions, token,
    url_secret,
};

const KEYS: &[&str] = &[
    "type",
    "deploymentType",
    "url",
    "user",
    "gitUser",
    "token",
    "all",
    "workspaces",
    "projects",
    "repos",
    "exclude",
    "revisions",
    "enforcePermissions",
    "enforcePermissionsForPublicRepos",
];
const EXCLUDE: &[&str] = &["archived", "forks", "repos"];

const NEED_TEXT: &str = "an API token of a dedicated workspace-admin account (app passwords are \
     refused; operator guide 2.2)";
const API_URL: &str = "https://api.bitbucket.org/2.0";

pub(super) fn map<'a>(cx: &mut Cx<'a>, n: &Node<'a>) -> Vec<Draft> {
    cx.unknown(n, KEYS);
    match n.get("deploymentType") {
        None => {}
        Some(t) => match t.str() {
            Some("cloud") => {}
            Some("server") => {
                cx.refuse(
                    &t.ptr,
                    "Bitbucket Data Center is not in this build (operator guide 2.2); every \
                     selected project and repository is not indexed",
                );
                return Vec::new();
            }
            _ => {
                cx.refuse(&t.ptr, "deploymentType must be \"cloud\" or \"server\"");
                return Vec::new();
            }
        },
    }
    if let Some(u) = n.get("url") {
        if let Some(why) = url_secret(cx, &u) {
            cx.refuse(&u.ptr, why);
            return Vec::new();
        }
        if u.str().map(|s| s.trim_end_matches('/')) != Some(API_URL) {
            cx.refuse(
                &u.ptr,
                "only the Bitbucket Cloud API URL https://api.bitbucket.org/2.0 is accepted",
            );
            return Vec::new();
        }
        cx.ok(
            &u.ptr,
            "Bitbucket Cloud -> base_url = https://api.bitbucket.org",
        );
    }
    if cx.flag(n.get("all")) {
        cx.refuse(
            &format!("{}/all", cx.ptr),
            "all is a Data Center key; it has no Cloud meaning here",
        );
        return Vec::new();
    }
    let mut workspaces: Vec<String> = Vec::new();
    let mut sel: Vec<PGlob> = Vec::new();
    let mut wider_at = None;
    for (p, s) in cx.strs(n.get("workspaces")) {
        if !valid_slug(s) {
            cx.fneg(
                &p,
                "workspace slug not valid for lanternfish; its repositories are not indexed",
            );
            continue;
        }
        let ws = group(&mut workspaces, s);
        let Some(g) = PGlob::under(&ws, Under::One) else {
            cx.fneg(&p, NAME_REFUSED);
            continue;
        };
        sel.push(g);
        wider_at.get_or_insert(p.clone());
        cx.ok(&p, format!("workspace {s} -> [host.bbc] workspaces {ws}"));
    }
    for (p, s) in cx.strs(n.get("repos")) {
        let Some((w, r)) = s
            .split_once('/')
            .filter(|(w, r)| valid_slug(w) && valid_slug(r))
        else {
            cx.fneg(
                &p,
                "repository not in the workspace/repo form lanternfish accepts; it is not indexed",
            );
            continue;
        };
        let ws = group(&mut workspaces, w);
        let Some(g) = PGlob::name(&format!("{ws}/{r}")) else {
            cx.fneg(&p, NAME_REFUSED);
            continue;
        };
        sel.push(g);
        cx.ok(&p, format!("repository {ws}/{r} -> selected"));
    }
    for (p, _) in cx.strs(n.get("projects")) {
        cx.fneg(
            &p,
            "project selections are not indexed: the branch policy cannot see a repository's \
             project",
        );
    }
    for key in ["user", "gitUser"] {
        if let Some(u) = n.get(key) {
            cx.not_tr(
                &u.ptr,
                "not carried: lanternfish sends the API token as a Bearer token",
            );
        }
    }
    let mut d = Draft::new(
        cx.label.to_ascii_lowercase(),
        "bbc",
        "https://api.bitbucket.org".into(),
    );
    if let Some(e) = cx.sub(n.get("exclude"), EXCLUDE) {
        if cx.flag(e.get("forks")) {
            d.forks_excl = true;
            cx.ok(
                &format!("{}/forks", e.ptr),
                "forks excluded -> match.forks = false",
            );
        }
        if cx.flag(e.get("archived")) {
            d.archived_excl = true;
            cx.ok(
                &format!("{}/archived", e.ptr),
                "no effect: Bitbucket Cloud has no archived repositories",
            );
        }
        // The source matches `workspace/PROJECTKEY/slug` (v5.1.16); the
        // policy sees `workspace/slug`, so the key segment is dropped and a
        // two-part pattern is dead.
        let t = super::target(d.kind);
        let mut excl = std::collections::BTreeSet::new();
        for (p, s) in cx.strs(e.get("repos")) {
            let pat = match Pat::check(s) {
                Ok(pat) => pat,
                Err(why) => {
                    cx.refuse(&p, super::grammar_refusal(why));
                    continue;
                }
            };
            match glob::exclusion(&pat, &t) {
                Ok(gs) if gs.is_empty() => cx.not_tr(&p, super::EXCL_DEAD),
                Ok(gs) => {
                    let reasons = glob::inexact_reasons(&pat, &t);
                    cx.differs(&p, super::excl_text(&reasons));
                    d.excl_src.push(ExclSrc {
                        item: cx.items.len() - 1,
                        globs: gs.clone(),
                        reasons,
                        written: vec![pat],
                        unknown_key: true,
                        fold: t.ignore_case,
                        unit: None,
                    });
                    excl.extend(gs);
                }
                Err(why) => cx.refuse(
                    &p,
                    format!(
                        "an exclusion pattern cannot be covered by a policy glob ({why}); \
                         dropping it would index what the source excluded"
                    ),
                ),
            }
        }
        d.excl = excl.into_iter().collect();
    }
    if sel.is_empty() {
        cx.refuse(&cx.ptr.clone(), EMPTY_SELECTION);
        return Vec::new();
    }
    if let Some(p) = wider_at {
        cx.wider(&p);
    }
    d.sel = Some(sel);
    d.bbc_workspaces = Some(workspaces);
    let (desc, ptr) = token(cx, n.get("token"));
    cx.differs(
        &ptr,
        "lanternfish's sync identity is a workspace admin's API token, not the source's reader \
         token",
    );
    d.cred = Some(Cred {
        cred_kind: "api_token".into(),
        username: None,
        scopes: Vec::new(),
        need_text: NEED_TEXT,
        desc,
        ptr,
    });
    d.revs = revisions(cx, n.get("revisions"), lanternfish_scm::caps::HostKind::Bbc);
    vec![d]
}

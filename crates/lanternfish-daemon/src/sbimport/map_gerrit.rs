//! Gerrit connections → `kind = "gerrit"` (design `sb-import.md` §5.5).

use std::collections::BTreeSet;

use super::glob::PGlob;
use super::walk::Node;
use super::{
    Cred, Cx, Draft, EMPTY_SELECTION, answer_ok, exclusions, https_url, plain_path, revisions,
};

const KEYS: &[&str] = &[
    "type",
    "url",
    "projects",
    "exclude",
    "revisions",
    "enforcePermissions",
    "enforcePermissionsForPublicRepos",
];
const EXCLUDE: &[&str] = &["projects", "readOnly", "hidden"];

const NEED_TEXT: &str = "an auth token (Gerrit 3.13+) of a dedicated account allowed to run \
     check.access on every project, sent with HTTP Basic (operator guide 2.2)";
const HARD: &str = "All-Users and All-Projects are never indexed (hard exclusion); the source never \
     indexes them either";
/// The projects the source always drops by exact name (v5.1.16) that
/// lanternfish's hard exclusion does not cover: excluded in the policy.
const SOURCE_DROPS: [&str; 2] = ["All-Avatars", "All-Archived-Projects"];
const DROPS_TEXT: &str = "the source never indexes All-Projects, All-Users, All-Avatars and \
     All-Archived-Projects; lanternfish never indexes the first two (hard exclusion), and the \
     generated policy excludes the other two by exact name";

/// A selection entry the source may read as a pattern: any glob or
/// extended-glob character.
fn is_pattern(s: &str) -> bool {
    s.contains([
        '*', '?', '[', ']', '{', '}', '(', ')', '|', '!', '+', '@', '\\',
    ])
}

pub(super) fn map<'a>(cx: &mut Cx<'a>, n: &Node<'a>) -> Vec<Draft> {
    cx.unknown(n, KEYS);
    let Some(u) = n.get("url") else {
        cx.refuse(&cx.ptr.clone(), "url is required for a Gerrit connection");
        return Vec::new();
    };
    let Some(url) = https_url(cx, &u, false) else {
        return Vec::new();
    };
    cx.ok(&u.ptr, format!("Gerrit {} -> base_url", url.origin));
    let mut d = Draft::new(cx.label.to_ascii_lowercase(), "gerrit", url.origin.clone());
    match n.get("projects") {
        None => {
            d.sel = None;
            cx.ok(
                &cx.ptr.clone(),
                "no projects list: every project (no sb-not-selected policy)",
            );
            cx.wider(&cx.ptr.clone());
        }
        Some(pn) => {
            let mut sel = BTreeSet::new();
            for (p, s) in cx.strs(Some(pn)) {
                // Version 1 scope (design §1): a project pattern refuses the
                // connection. Translated "less", a pattern's `*` also matched
                // dot-named projects the source's dialect may skip (a
                // widening); literal names stay supported.
                if is_pattern(s) {
                    cx.refuse(
                        &p,
                        format!(
                            "a Gerrit project selection pattern is {}",
                            super::V1_UNSUPPORTED
                        ),
                    );
                } else if !plain_path(s) {
                    cx.fneg(
                        &p,
                        "project name not in the charset lanternfish accepts; it is not indexed",
                    );
                } else if s == "All-Users" || s == "All-Projects" {
                    cx.ok(&p, HARD);
                } else if let Some(g) = PGlob::name(s) {
                    sel.insert(g);
                    cx.ok(&p, format!("project {s} -> selected"));
                } else {
                    cx.fneg(&p, super::NAME_REFUSED);
                }
            }
            if cx.refused {
                return Vec::new();
            }
            if sel.is_empty() {
                cx.refuse(&cx.ptr.clone(), EMPTY_SELECTION);
                return Vec::new();
            }
            d.sel = Some(sel.into_iter().collect());
        }
    }
    let mut hidden = false;
    if let Some(e) = cx.sub(n.get("exclude"), EXCLUDE) {
        if cx.flag(e.get("readOnly")) {
            cx.refuse(
                &format!("{}/readOnly", e.ptr),
                "exclude.readOnly: read-only projects cannot be told apart in the branch policy; \
                 dropping it would index what the source excluded",
            );
        }
        hidden = cx.flag(e.get("hidden"));
        if hidden {
            cx.ok(
                &format!("{}/hidden", e.ptr),
                "hidden projects excluded: lanternfish never indexes hidden projects",
            );
        }
        // The source's schema calls these specific project names; its code
        // (v5.1.16) matches them as globs, as here.
        let pats = cx.strs(e.get("projects"));
        exclusions(cx, &pats, &super::target(d.kind), &mut d);
    }
    for name in SOURCE_DROPS {
        match PGlob::name(name) {
            Some(g) => d.excl.push(g),
            None => cx.refuse(
                &cx.ptr.clone(),
                "internal: a fixed project name is not a glob",
            ),
        }
    }
    d.excl.sort();
    d.excl.dedup();
    cx.ok(&cx.ptr.clone(), DROPS_TEXT);
    if !hidden {
        cx.fneg(
            &cx.ptr.clone(),
            "hidden projects the source could read are not indexed (lanternfish never indexes \
             hidden projects)",
        );
    }
    let username = match cx.answers.and_then(|a| a.username.clone()) {
        Some(u) if answer_ok(&u) => Some(u),
        _ => {
            cx.need(
                "username".into(),
                "the Gerrit account lanternfish signs in as (its HTTP password goes in the \
                 secret file)",
            );
            None
        }
    };
    cx.differs(
        &cx.ptr.clone(),
        "the source read Gerrit anonymously; lanternfish reads every project its account can \
         check.access (and each user sees only what Gerrit lets them read)",
    );
    d.cred = Some(Cred {
        cred_kind: "basic".into(),
        username,
        scopes: Vec::new(),
        need_text: NEED_TEXT,
        desc: "none (the source cannot authenticate to Gerrit)".into(),
        ptr: cx.ptr.clone(),
    });
    d.revs = revisions(
        cx,
        n.get("revisions"),
        lanternfish_scm::caps::HostKind::Gerrit,
    );
    vec![d]
}

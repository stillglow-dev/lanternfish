//! Gitea connections → `kind = "gitea"` or `"forgejo"` (design
//! `sb-import.md` §5.4).

use super::glob::{PGlob, Under};
use super::walk::Node;
use super::{Cred, Cx, Draft, EMPTY_SELECTION, exclusions, https_url, plain_seg, revisions, token};

const KEYS: &[&str] = &[
    "type",
    "url",
    "token",
    "orgs",
    "repos",
    "users",
    "exclude",
    "revisions",
    "enforcePermissions",
    "enforcePermissionsForPublicRepos",
];
const EXCLUDE: &[&str] = &["forks", "archived", "repos"];

const NEED_TEXT: &str = "a full-scope token (scopes = all) of a site administrator (operator \
     guide 2.2)";

pub(super) fn map<'a>(cx: &mut Cx<'a>, n: &Node<'a>) -> Vec<Draft> {
    cx.unknown(n, KEYS);
    let gitea_com = "gitea.com is refused: lanternfish's Gitea sync identity must be a site \
                     administrator, which no operator is on gitea.com; every repository of this \
                     connection is not indexed";
    let Some(u) = n.get("url") else {
        cx.refuse(&cx.ptr.clone(), gitea_com);
        return Vec::new();
    };
    let Some(url) = https_url(cx, &u, false) else {
        return Vec::new();
    };
    if url.hostname() == "gitea.com" {
        cx.refuse(&u.ptr, gitea_com);
        return Vec::new();
    }
    cx.ok(&u.ptr, format!("Gitea {} -> base_url", url.origin));
    let kind = match cx.answers.and_then(|a| a.kind.as_deref()) {
        None | Some("gitea") => "gitea",
        Some("forgejo") => "forgejo",
        Some(_) => {
            cx.need("kind".into(), "gitea or forgejo");
            "gitea"
        }
    };
    let mut sel: Vec<PGlob> = Vec::new();
    let mut wider_at = None;
    for key in ["orgs", "users"] {
        for (p, s) in cx.strs(n.get(key)) {
            if !plain_seg(s) {
                cx.fneg(&p, "owner name not in the charset lanternfish accepts; its repositories are not indexed");
                continue;
            }
            let Some(g) = PGlob::under(s, Under::One) else {
                cx.fneg(&p, super::NAME_REFUSED);
                continue;
            };
            sel.push(g);
            wider_at.get_or_insert(p.clone());
            cx.ok(&p, format!("owner {s} -> selected as {s}/*"));
        }
    }
    for (p, s) in cx.strs(n.get("repos")) {
        let ok = s
            .split_once('/')
            .is_some_and(|(o, r)| plain_seg(o) && plain_seg(r));
        if !ok {
            cx.fneg(
                &p,
                "repository not in the owner/name form lanternfish accepts; it is not indexed",
            );
            continue;
        }
        let Some(g) = PGlob::name(s) else {
            cx.fneg(&p, super::NAME_REFUSED);
            continue;
        };
        sel.push(g);
        cx.ok(&p, format!("repository {s} -> selected"));
    }
    let mut d = Draft::new(cx.label.to_ascii_lowercase(), kind, url.origin.clone());
    if let Some(e) = cx.sub(n.get("exclude"), EXCLUDE) {
        if cx.flag(e.get("forks")) {
            d.forks_excl = true;
            cx.residual(
                &format!("{}/forks", e.ptr),
                "forks excluded -> match.forks = false; this relies on Gitea listing the parent \
                 of every fork (unverified S34)",
            );
        }
        if cx.flag(e.get("archived")) {
            d.archived_excl = true;
            cx.ok(
                &format!("{}/archived", e.ptr),
                "archived repositories excluded -> match.archived = false",
            );
        }
        let pats = cx.strs(e.get("repos"));
        exclusions(cx, &pats, &super::target(d.kind), &mut d);
    }
    if sel.is_empty() {
        cx.refuse(&cx.ptr.clone(), EMPTY_SELECTION);
        return Vec::new();
    }
    if let Some(p) = wider_at {
        cx.wider(&p);
    }
    d.sel = Some(sel);
    let (desc, ptr) = token(cx, n.get("token"));
    cx.differs(
        &ptr,
        "lanternfish's sync identity is a site administrator's full-scope token, not the source's \
         reader token; public repositories are sign-in only (anonymous_public unset)",
    );
    d.cred = Some(Cred {
        cred_kind: "token".into(),
        username: None,
        scopes: vec!["all".into()],
        need_text: NEED_TEXT,
        desc,
        ptr,
    });
    // `kind` is "gitea" or "forgejo" above; anything else refuses the
    // connection rather than guessing a kind whose ref caps may differ.
    let Some(host_kind) = lanternfish_scm::caps::HostKind::parse(kind) else {
        cx.refuse(
            &cx.ptr.clone(),
            "internal: the host kind is not known; please report this",
        );
        return Vec::new();
    };
    d.revs = revisions(cx, n.get("revisions"), host_kind);
    vec![d]
}

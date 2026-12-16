//! GitLab connections → `kind = "gitlab"` (design `sb-import.md` §5.3).

use super::glob::{PGlob, Under};
use super::model::Class;
use super::walk::Node;
use super::{
    Cred, Cx, Draft, EMPTY_SELECTION, FORKS_REFUSED, TOPICS_REFUSED, exclusions, https_url,
    plain_path, plain_seg, revisions, token, url_secret,
};

const KEYS: &[&str] = &[
    "type",
    "url",
    "webUrl",
    "token",
    "all",
    "users",
    "groups",
    "projects",
    "topics",
    "exclude",
    "revisions",
    "enforcePermissions",
    "enforcePermissionsForPublicRepos",
];
const EXCLUDE: &[&str] = &[
    "forks",
    "archived",
    "userOwnedProjects",
    "projects",
    "topics",
];

const NEED_TEXT: &str = "a personal access token of a dedicated GitLab administrator with no \
     memberships, scopes read_api, sudo and read_repository (and admin mode when Admin Mode is on; \
     operator guide 2.2.2)";

pub(super) fn map<'a>(cx: &mut Cx<'a>, n: &Node<'a>) -> Vec<Draft> {
    cx.unknown(n, KEYS);
    let gitlab_com = "gitlab.com is not supported in this build (operator guide 2.2); every \
                      project of this connection is not indexed";
    let Some(u) = n.get("url") else {
        cx.refuse(&cx.ptr.clone(), gitlab_com);
        return Vec::new();
    };
    let Some(url) = https_url(cx, &u, false) else {
        return Vec::new();
    };
    if url.hostname() == "gitlab.com" {
        cx.refuse(&u.ptr, gitlab_com);
        return Vec::new();
    }
    cx.ok(&u.ptr, format!("GitLab {} -> base_url", url.origin));
    if let Some(w) = n.get("webUrl") {
        // Never written anywhere, so it is not refused; a credential in it
        // is still reported by location, to be rotated.
        url_secret(cx, &w);
        cx.not_tr(&w.ptr, "webUrl is used for links only; not carried");
    }
    let all = cx.flag(n.get("all"));
    let mut sel: Vec<PGlob> = Vec::new();
    let (mut n_groups, mut n_users, mut n_projects) = (0, 0, 0);
    let mut wider_at = None;
    for (p, s) in cx.strs(n.get("groups")) {
        if !plain_path(s) {
            cx.fneg(
                &p,
                "group path not in the charset lanternfish accepts; its projects are not indexed",
            );
            continue;
        }
        let Some(g) = PGlob::under(s, Under::Any) else {
            cx.fneg(&p, super::NAME_REFUSED);
            continue;
        };
        sel.push(g);
        n_groups += 1;
        wider_at.get_or_insert(p.clone());
        // Round 7, review 6 item 3: the source lists a group's projects
        // with Groups.allProjects(group, {perPage, includeSubgroups}) and no
        // withShared (gitlab.ts:92-95 at v5.1.16, read), so GitLab's default
        // with_shared=true applies (GitLab's API documentation; not run
        // against a GitLab here): projects shared into the group from other
        // namespaces were indexed, and `group/**` does not select them.
        cx.push_class(
            &p,
            Class::PossibleFalseNegative,
            format!(
                "group {s} (with subgroups) -> selected as {s}/**; projects shared into the group \
                 from other namespaces may be missing: the source listed the group's projects \
                 without excluding shared ones (GitLab includes them by default; unverified \
                 against a live GitLab), and the policy selects only paths under {s}/. Add a \
                 shared project's own namespace or path to the selection to index it"
            ),
        );
    }
    for (p, s) in cx.strs(n.get("users")) {
        if !plain_seg(s) {
            cx.fneg(
                &p,
                "user name not in the charset lanternfish accepts; its projects are not indexed",
            );
            continue;
        }
        let Some(g) = PGlob::under(s, Under::One) else {
            cx.fneg(&p, super::NAME_REFUSED);
            continue;
        };
        sel.push(g);
        n_users += 1;
        wider_at.get_or_insert(p.clone());
        cx.residual(
            &p,
            format!(
                "user {s}'s personal namespace -> selected as {s}/* (the namespace path is taken \
                 to equal the username, unverified S29)"
            ),
        );
    }
    for (p, s) in cx.strs(n.get("projects")) {
        if !plain_path(s) || !s.contains('/') {
            cx.fneg(&p, "project path not in the namespace/project form lanternfish accepts; it is not indexed");
            continue;
        }
        let Some(g) = PGlob::name(s) else {
            cx.fneg(&p, super::NAME_REFUSED);
            continue;
        };
        sel.push(g);
        n_projects += 1;
        cx.ok(&p, format!("project {s} -> selected"));
    }
    if !cx.strs(n.get("topics")).is_empty() {
        cx.refuse(&format!("{}/topics", cx.ptr), TOPICS_REFUSED);
    }
    let mut d = Draft::new(cx.label.to_ascii_lowercase(), "gitlab", url.origin.clone());
    if let Some(e) = cx.sub(n.get("exclude"), EXCLUDE) {
        if cx.flag(e.get("forks")) {
            cx.refuse(&format!("{}/forks", e.ptr), FORKS_REFUSED);
        }
        if cx.flag(e.get("archived")) {
            d.archived_excl = true;
            cx.ok(
                &format!("{}/archived", e.ptr),
                "archived projects excluded -> match.archived = false",
            );
        }
        if cx.flag(e.get("userOwnedProjects")) {
            let ptr = format!("{}/userOwnedProjects", e.ptr);
            if !all && n_users == 0 && n_projects == 0 && n_groups > 0 {
                cx.ok(&ptr, "no effect: the selection is groups only");
            } else {
                cx.refuse(
                    &ptr,
                    "exclude.userOwnedProjects: a personal namespace cannot be told from a group \
                     by its path, so it cannot be honoured outside a groups-only selection",
                );
            }
        }
        if !cx.strs(e.get("topics")).is_empty() {
            cx.refuse(&format!("{}/topics", e.ptr), TOPICS_REFUSED);
        }
        let pats = cx.strs(e.get("projects"));
        exclusions(cx, &pats, &super::target(d.kind), &mut d);
    }
    if all {
        d.sel = None;
        let p = format!("{}/all", cx.ptr);
        cx.ok(
            &p,
            "all: every project of the instance (no sb-not-selected policy)",
        );
        cx.wider(&p);
    } else if sel.is_empty() {
        cx.refuse(&cx.ptr.clone(), EMPTY_SELECTION);
        return Vec::new();
    } else {
        d.sel = Some(sel);
        if let Some(p) = wider_at {
            cx.wider(&p);
        }
    }
    let (desc, ptr) = token(cx, n.get("token"));
    cx.differs(
        &ptr,
        "lanternfish's sync identity is an administrator's token, not the source's reader token",
    );
    d.cred = Some(Cred {
        cred_kind: "pat".into(),
        username: None,
        scopes: vec!["read_api".into(), "sudo".into(), "read_repository".into()],
        need_text: NEED_TEXT,
        desc,
        ptr,
    });
    d.revs = revisions(
        cx,
        n.get("revisions"),
        lanternfish_scm::caps::HostKind::GitLab,
    );
    vec![d]
}

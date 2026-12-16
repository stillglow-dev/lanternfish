# Regenerate: python3 -I gen.py > stand.json (from this directory).
#
# Synthesizes the GitHub fixture for tests/github_fixtures.rs.
# NOT a capture: no GitHub or GHES stand has run, and no token was used.
# Every name, id and account is synthetic (example.test).
#
# Each exchange carries a "provenance" tag (docs/design/scm-github.md §14.1):
#   docs          the REST reference read 2026-12-02 documents the endpoint,
#                 its status and the fields used: repository /
#                 minimal-repository (id, name, private, visibility,
#                 archived, disabled, fork, default_branch, pushed_at,
#                 owner, parent) [GH10]; /installation/repositories
#                 (total_count, repositories) [GH11]; organization (id,
#                 login) [GH49]; installation (id, account,
#                 repository_selection, permissions, suspended_at) and the
#                 access-token response (token, expires_at, permissions)
#                 [GH50]; collaborator (id, login, permissions) [GH12];
#                 pull-request-simple (number, state, head, base,
#                 updated_at) [GH62]; the user (id, login); 404 on a repo.
#   docs-example  a literal from the documentation: the `link` header in
#                 the by-id form (`/repositories/1300192/issues?page=4`,
#                 [GH37]) as the shape of our by-id `next` links.
#   inferred      a shape or status the documentation does not give: an
#                 internal repository's `private: true` (F16, Q3), the
#                 rate-limit 403 bodies and headers (F53, Q11), the
#                 collaborator 403 body for a narrowed token (F69, Q8),
#                 x-ratelimit-* values, the hook secret masked as
#                 "********" on read-back (F65, Q16), and an internal
#                 repository's collaborator rows holding the owners only
#                 (F28, Q2). Each is a line in the status doc's "a live run
#                 must confirm" list.
# Slice 2 adds (docs unless noted): collaborators with affiliation=all
# (id, login, permissions, role_name) [GH12]; organisation members
# (id, login) [GH21]; GET /user/installations/{id}/repositories and
# GET /user/repos (permissions per row) [GH11, GH10]; organisation hooks
# and their deliveries (id, active, events, config, status_code) [GH46].
# The readers each user should end up with are in expected.tsv.
import json

API = "https://api.github.example.test"
L = 2  # per_page in tests
EX = []

def add(path, body, label, status=200, prov="docs", headers=None, method="GET"):
    EX.append({"method": method, "path": path, "sudo": label, "status": status,
               "headers": headers or {}, "body": body, "provenance": prov})

ORG = {"acme": 100, "tools": 200}
# alice: an acme owner; bob: an acme member through a team; carol: an
# acme member through a child team (the listing includes child teams'
# members, F26); dave: an acme member with no grant (base permission
# none); erin: an outside collaborator of acme/app; frank: a member of
# tools only.
ACCT = {"sync-bot": 9, "alice": 11, "bob": 12, "carol": 13, "dave": 14,
        "erin": 15, "frank": 16}

def owner(org):
    return {"login": org, "id": ORG[org], "type": "Organization"}

# (id, name, org, private, visibility, archived, disabled, fork_of)
REPOS = [
    (1001, "app", "acme", True, "private", False, False, None),
    (1002, "site", "acme", False, "public", False, False, None),
    # F16 is ND: an internal row with private=true (the narrow reading).
    (1003, "handbook", "acme", True, "internal", False, False, None),
    (1004, "old", "acme", False, "public", True, False, None),
    (1005, "frozen", "acme", True, "private", False, True, None),
    (1006, "app-fork", "acme", True, "private", False, False, 1001),
    (2001, "lib", "tools", True, "private", False, False, None),
]
BY_NAME = {r[1]: r for r in REPOS}

def repo(name, full=False):
    rid, n, org, private, vis, archived, disabled, fork_of = BY_NAME[name]
    r = {"id": rid, "node_id": f"R_{rid}", "name": n, "full_name": f"{org}/{n}",
         "private": private, "visibility": vis, "archived": archived,
         "disabled": disabled, "fork": fork_of is not None,
         "default_branch": "main", "owner": owner(org),
         "pushed_at": "2026-11-30T12:00:00Z", "updated_at": "2026-11-30T12:00:00Z",
         # Never used (S7): clone URLs are built from git_base and names.
         "clone_url": "https://evil.example.test/x.git",
         "html_url": "https://evil.example.test/x",
         "permissions": {"admin": False, "maintain": False, "push": False,
                         "triage": False, "pull": True}}
    if full and fork_of:
        p = [x for x in REPOS if x[0] == fork_of][0]
        r["parent"] = {"id": p[0], "name": p[1], "full_name": f"{p[2]}/{p[1]}",
                       "owner": owner(p[2])}
    return r

def link(base_by_id, page, last):
    parts = []
    if page < last:
        parts.append(f'<{API}{base_by_id}page={page + 1}>; rel="next"')
        parts.append(f'<{API}{base_by_id}page={last}>; rel="last"')
    if page > 1:
        parts.append(f'<{API}{base_by_id}page={page - 1}>; rel="prev"')
        parts.append(f'<{API}{base_by_id}page=1>; rel="first"')
    return ", ".join(parts)

def chunks(rows):
    return [rows[i:i + L] for i in range(0, len(rows), L)] or [[]]

ACME = [repo(r[1]) for r in REPOS if r[2] == "acme"]
TOOLS = [repo(r[1]) for r in REPOS if r[2] == "tools"]

# --- PAT mode: /orgs/{org}/repos, `next` in the by-id form (F6). ---------
def pat_listing(org, rows, label="pat"):
    pages = chunks(rows)
    q = "type=all&sort=created&direction=asc"
    for i, chunk in enumerate(pages, 1):
        h = {}
        lk = link(f"/organizations/{ORG[org]}/repos?{q}&per_page={L}&", i, len(pages))
        if lk:
            h["link"] = lk
        add(f"/orgs/{org}/repos?{q}&per_page={L}&page={i}", chunk, label,
            prov="docs-example" if lk else "docs", headers=h)

pat_listing("acme", ACME)
pat_listing("tools", TOOLS)
for org, oid in ORG.items():
    for label in ["pat", "inst-" + org]:
        add(f"/orgs/{org}", {"login": org, "id": oid, "node_id": f"O_{oid}"}, label)

# --- App mode: /installation/repositories with each org's token. --------
def inst_listing(org, rows):
    pages = chunks(rows)
    label = "inst-" + org
    for i, chunk in enumerate(pages, 1):
        h = {}
        lk = link("/installation/repositories?per_page=2&", i, len(pages))
        if lk:
            h["link"] = lk
        add(f"/installation/repositories?per_page={L}&page={i}",
            {"total_count": len(rows), "repository_selection": "all",
             "repositories": chunk}, label, headers=h)
    add("/installation/repositories?per_page=1&page=1",
        {"total_count": len(rows), "repository_selection": "all",
         "repositories": rows[:1]}, label)

inst_listing("acme", ACME)
inst_listing("tools", TOOLS)

INST = {"acme": 501, "tools": 502}
READ = {"contents": "read", "metadata": "read", "members": "read",
        "pull_requests": "read"}

def installation(org, perms=None, suspended=None, account=None):
    return {"id": INST[org], "account": {"login": org, "id": account or ORG[org],
                                         "type": "Organization"},
            "app_id": 77, "app_slug": "lanternfish-test", "target_type": "Organization",
            "repository_selection": "all", "permissions": perms or READ,
            "events": [], "suspended_at": suspended}

for org in ORG:
    add(f"/orgs/{org}/installation", installation(org), "app")
    add(f"/app/installations/{INST[org]}/access_tokens",
        {"token": f"ghs_{org}-token", "expires_at": "2027-01-15T09:00:00Z",
         "permissions": {"contents": "read", "metadata": "read", "members": "read"},
         "repository_selection": "all"},
        "app", status=201, method="POST")

# --- Repository reads (both identities). --------------------------------
for label in ["pat", "inst-acme"]:
    for name in ["app", "app-fork", "site", "handbook", "old", "frozen"]:
        add(f"/repos/acme/{name}", repo(name, full=True), label)
    add("/repos/acme/gone", {"message": "Not Found",
                             "documentation_url": "https://docs.github.com/rest"},
        label, status=404)
add("/repos/tools/lib", repo("lib", full=True), "pat")
add("/repos/tools/lib", repo("lib", full=True), "inst-tools")

# --- Pull requests of acme/app: same-repo and fork heads. ---------------
def pull(n, head_ref, head_repo, base=1001):
    return {"number": n, "state": "open", "title": f"PR {n}",
            "head": {"ref": head_ref, "sha": "0" * 40,
                     "repo": {"id": head_repo, "name": "x"} if head_repo else None},
            "base": {"ref": "main", "sha": "1" * 40, "repo": {"id": base, "name": "app"}},
            "updated_at": "2026-11-30T12:00:00Z"}

PULLS = [pull(1, "feature/x", 1001), pull(2, "fix", 7777), pull(3, "topic/y", 1001),
         pull(4, "gone-fork", None)]
for label in ["pat", "inst-acme"]:
    pages = chunks(PULLS)
    q = "state=open&sort=created&direction=asc"
    for i, chunk in enumerate(pages, 1):
        h = {}
        lk = link(f"/repositories/1001/pulls?{q}&per_page={L}&", i, len(pages))
        if lk:
            h["link"] = lk
        add(f"/repos/acme/app/pulls?{q}&per_page={L}&page={i}", chunk, label, headers=h)
    add(f"/repos/acme/site/pulls?{q}&per_page={L}&page=1", [], label)

# --- Credential validation. ---------------------------------------------
add("/user", {"login": "sync-bot", "id": ACCT["sync-bot"], "type": "User"}, "pat")
for org, first in [("acme", "app"), ("tools", "lib")]:
    q = "type=all&sort=created&direction=asc"
    add(f"/orgs/{org}/repos?{q}&per_page=1&page=1", [repo(first)], "pat")
    collab = [{"login": "sync-bot", "id": ACCT["sync-bot"], "type": "User",
               "permissions": {"pull": True, "triage": True, "push": True,
                               "maintain": True, "admin": True},
               "role_name": "admin"}]
    for label in ["pat", "inst-" + org]:
        add(f"/repos/{org}/{first}/collaborators?per_page=1&page=1", collab, label)

# --- Slice 2: collaborators (F26), paged, `next` in the by-id form. ------
# Rows: (account, permissions). Organisation owners appear on every repo of
# their organisation (F26). No `permission` parameter is ever sent (R2).
ADMIN = {"pull": True, "triage": True, "push": True, "maintain": True, "admin": True}
PUSH = {"pull": True, "triage": True, "push": True, "maintain": False, "admin": False}
PULL = {"pull": True, "triage": False, "push": False, "maintain": False, "admin": False}
COLLABS = {
    "app": [("sync-bot", ADMIN), ("alice", ADMIN), ("bob", PUSH), ("carol", PULL),
            ("erin", PULL)],
    "site": [("sync-bot", ADMIN), ("alice", ADMIN), ("bob", PUSH)],
    # Internal: the listing has the owners only; members come from the
    # member list (internal_audience = owning_org). Whether GitHub would
    # list every member here is ND (F28, Q2): the narrow reading.
    "handbook": [("sync-bot", ADMIN), ("alice", ADMIN)],
    "old": [("sync-bot", ADMIN), ("alice", ADMIN)],
    "frozen": [("sync-bot", ADMIN), ("alice", ADMIN)],
    "app-fork": [("sync-bot", ADMIN), ("alice", ADMIN), ("bob", PUSH)],
    "lib": [("sync-bot", ADMIN), ("alice", ADMIN), ("frank", PULL)],
}

def collab(name, perms):
    return {"login": name, "id": ACCT[name], "node_id": f"U_{ACCT[name]}",
            "type": "User", "site_admin": False, "permissions": perms,
            "role_name": "admin" if perms["admin"] else ("write" if perms["push"] else "read"),
            "url": "https://evil.example.test/users/x"}

for name, rows in COLLABS.items():
    rid, n, org = BY_NAME[name][:3]
    pages = chunks([collab(a, p) for a, p in rows])
    q = "affiliation=all"
    for label in ["pat", "inst-" + org]:
        for i, chunk in enumerate(pages, 1):
            h = {}
            lk = link(f"/repositories/{rid}/collaborators?{q}&per_page={L}&", i, len(pages))
            if lk:
                h["link"] = lk
            add(f"/repos/{org}/{n}/collaborators?{q}&per_page={L}&page={i}", chunk, label,
                prov="docs-example" if lk else "docs", headers=h)

# --- Organisation members (F30), role=all. ------------------------------
MEMBERS = {"acme": ["sync-bot", "alice", "bob", "carol", "dave"],
           "tools": ["sync-bot", "alice", "frank"]}
for org, names in MEMBERS.items():
    pages = chunks([{"login": a, "id": ACCT[a], "type": "User"} for a in names])
    for label in ["pat", "inst-" + org]:
        for i, chunk in enumerate(pages, 1):
            h = {}
            lk = link(f"/organizations/{ORG[org]}/members?role=all&per_page={L}&", i,
                      len(pages))
            if lk:
                h["link"] = lk
            add(f"/orgs/{org}/members?role=all&per_page={L}&page={i}", chunk, label,
                prov="docs-example" if lk else "docs", headers=h)

# --- User-centric listings (F32) with each user's own token. ------------
USERS = {"alice": ["app", "site", "handbook", "old", "frozen", "app-fork", "lib"],
         "erin": ["app"]}
def personal(owner_name, rid):
    return {"id": rid, "name": f"{owner_name}-dotfiles", "private": True,
            "visibility": "private", "owner": {"login": owner_name, "id": ACCT[owner_name],
                                               "type": "User"},
            "permissions": ADMIN}

for u, names in USERS.items():
    label = "user-" + u
    add("/user", {"login": u, "id": ACCT[u], "type": "User"}, label)
    # App mode: the sync App's installation per organisation.
    for org in ORG:
        rows = [dict(repo(n), permissions=PULL) for n in names if BY_NAME[n][2] == org]
        pages = chunks(rows)
        base = f"/user/installations/{INST[org]}/repositories"
        for i, chunk in enumerate(pages, 1):
            h = {}
            lk = link(f"{base}?per_page={L}&", i, len(pages))
            if lk:
                h["link"] = lk
            add(f"{base}?per_page={L}&page={i}",
                {"total_count": len(rows), "repositories": chunk}, label, headers=h)
    # PAT mode: /user/repos spans every owner; a personal repo is filtered.
    rows = [dict(repo(n), permissions=PULL) for n in names] + [personal(u, 9000 + ACCT[u])]
    pages = chunks(rows)
    q = "affiliation=owner,collaborator,organization_member&sort=created&direction=asc"
    for i, chunk in enumerate(pages, 1):
        h = {}
        lk = link(f"/user/repos?{q}&per_page={L}&", i, len(pages))
        if lk:
            h["link"] = lk
        add(f"/user/repos?{q}&per_page={L}&page={i}", chunk, label, headers=h)

# --- Organisation hooks (F65). -------------------------------------------
HOOK_EVENTS = ["push", "create", "delete", "repository", "public", "member",
               "membership", "organization", "team", "team_add"]
RECEIVER = "https://hooks.example.test/gh/acme"
def hook(hid):
    # Whether the secret is masked on read-back is ND (F65, Q16): inferred.
    return {"id": hid, "type": "Organization", "name": "web", "active": True,
            "events": HOOK_EVENTS,
            "config": {"url": RECEIVER, "content_type": "json", "insecure_ssl": "0",
                       "secret": "********"},
            "ping_url": "https://evil.example.test/ping"}
for label in ["pat", "inst-acme"]:
    add("/orgs/acme/hooks", hook(7001), label, status=201, method="POST")
    add("/orgs/acme/hooks/7001", hook(7001), label)
    add("/orgs/acme/hooks/7001/deliveries?per_page=30",
        [{"id": 1, "guid": "0b989ba4-242f-11e5-81e1-c7b6966d2516",
          "delivered_at": "2026-11-30T12:00:00Z", "redelivery": False,
          "status_code": 200, "status": "OK", "event": "push", "action": None,
          "throttled_at": None}], label)

print(json.dumps({"origin": API, "orgs": ORG, "installations": INST, "accounts": ACCT,
                  "members": MEMBERS, "receiver": RECEIVER,
                  "repos": {r[1]: r[0] for r in REPOS}, "exchanges": EX},
                 indent=1, sort_keys=True))

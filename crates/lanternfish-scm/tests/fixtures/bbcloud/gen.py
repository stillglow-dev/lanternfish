# Regenerate: python3 -I gen.py > stand.json (from this directory).
#
# Synthesizes the Bitbucket Cloud fixture for tests/bbcloud_fixtures.rs.
# NOT a capture of a private workspace: no Bitbucket Cloud stand has run.
# Every name, uuid and account is synthetic (example.test).
#
# Each exchange carries a "provenance" tag:
#   swagger     the v3 swagger [BC6] (read 2026-12-01) documents the
#               endpoint, its status and the fields used: paginated_*
#               envelope (size/page/pagelen/next/values), repository
#               (uuid, full_name, is_private, parent, scm, project,
#               mainbranch, updated_on), workspace (uuid, slug),
#               workspace_access (administrator, workspace), user (uuid,
#               account_id), pullrequest (id, state, source, destination,
#               updated_on), error ({type, error: {message, detail}}),
#               403 "not an owner" on workspace hooks, 403 "not an admin"
#               on workspace permissions.
#   live-shape  the shape of a live anonymous page of
#               /2.0/repositories/{workspace}?pagelen=2&sort=created_on
#               [BCX1] (2026-12-01): the same envelope plus `slug` and
#               `workspace` on every row (absent from the swagger schema),
#               `next` an absolute URL echoing our query; values synthetic.
#   inferred    not documented anywhere we could read: an access token's
#               401 on /2.0/user, a `CHANGE-####` code in an error body
#               (R§1.6, [BC23]; the community page did not render), the
#               app-password wording of a 401, the X-RateLimit-* headers on
#               an access-token response ([BC9] names them, values ours),
#               and 429 without Retry-After ([BC9] documents neither).
import json

API = "https://api.bbc.example.test"
L = 2   # repo page_len in tests
PL = 2  # pr_page_len in tests
EX = []

def enc(u):
    return u.replace("{", "%7B").replace("}", "%7D")

def add(path, body, label, status=200, prov="swagger", headers=None, method="GET"):
    EX.append({"method": method, "path": path, "sudo": label, "status": status,
               "headers": headers or {}, "body": body, "provenance": prov})

def err(msg, detail=None):
    e = {"message": msg}
    if detail:
        e["detail"] = detail
    return {"type": "error", "error": e}

def uuid(n):
    return "{%08x-0000-4000-8000-%012x}" % (n >> 48, n & 0xFFFFFFFFFFFF)

WS = {"acme": uuid(0xA0000000 << 48 | 1), "beta": uuid(0xB0000000 << 48 | 2)}
PROJ = {"P1": uuid(0xC0000000 << 48 | 1), "P2": uuid(0xC0000000 << 48 | 2), "Q1": uuid(0xC0000000 << 48 | 3)}
R = {n: uuid(0xD0000000 << 48 | i) for i, n in enumerate(["app", "lib", "tools", "site"], 1)}
ACCT = {n: uuid(0xE0000000 << 48 | i) for i, n in
        enumerate(["sync", "owner", "alice", "bob", "carol", "dave"], 1)}
HOOK = {"acme": uuid(0xF0000000 << 48 | 1)}

def repo(name, ws, proj, private, parent=None, with_ws=True):
    r = {"type": "repository", "uuid": R[name], "slug": name,
         "full_name": f"{ws}/{name}", "name": name.title(), "scm": "git",
         "is_private": private,
         "project": {"type": "project", "uuid": PROJ[proj], "key": proj},
         "mainbranch": {"type": "branch", "name": "main"},
         "parent": {"type": "repository", "uuid": R[parent]} if parent else None,
         "created_on": "2026-01-01T00:00:00.000000+00:00",
         "updated_on": "2026-11-30T12:00:00.000000+00:00",
         "links": {"clone": [{"name": "https", "href": "https://evil.example.test/x.git"}]}}
    if with_ws:
        r["workspace"] = {"type": "workspace", "uuid": WS[ws], "slug": ws}
    return r

def listing(ws, rows, label="inv"):
    base = f"/2.0/repositories/{enc(WS[ws])}"
    pages = [rows[i:i + L] for i in range(0, len(rows), L)] or [[]]
    for i, chunk in enumerate(pages, 1):
        body = {"pagelen": L, "size": len(rows), "page": i, "values": chunk}
        if i < len(pages):
            # Raw braces on purpose: the adapter compares decoded paths.
            body["next"] = f"{API}/2.0/repositories/{WS[ws]}?pagelen={L}&sort=created_on&page={i + 1}"
        add(f"{base}?pagelen={L}&sort=created_on&page={i}", body, label, prov="live-shape")

for label in ["inv", "perms", "hooks"]:
    for ws, u in WS.items():
        add(f"/2.0/workspaces/{ws}", {"type": "workspace", "uuid": u, "slug": ws,
                                      "name": ws.title(), "is_private": True}, label)

listing("acme", [repo("app", "acme", "P1", True),
                 repo("lib", "acme", "P1", False),
                 repo("tools", "acme", "P2", True, parent="app")])
listing("beta", [repo("site", "beta", "Q1", True, with_ws=False)])

add(f"/2.0/repositories/{enc(WS['acme'])}/{enc(R['app'])}", repo("app", "acme", "P1", True), "inv")
add(f"/2.0/repositories/{enc(WS['acme'])}/{enc(R['lib'])}", err("Repository not found"), "inv", status=404)

def pr(i, src, branch, dest="app"):
    return {"type": "pullrequest", "id": i, "state": "OPEN", "title": f"PR {i}",
            "source": {"repository": {"type": "repository", "uuid": R[src]},
                       "branch": {"name": branch}, "commit": {"hash": "0" * 12}},
            "destination": {"repository": {"type": "repository", "uuid": R[dest]},
                            "branch": {"name": "main"}},
            "updated_on": "2026-11-30T12:00:00.000000+00:00"}

prs = [pr(1, "app", "feature/x"), pr(2, "tools", "fix"), pr(3, "app", "topic/y")]
pbase = f"/2.0/repositories/{enc(WS['acme'])}/{enc(R['app'])}/pullrequests"
add(f"{pbase}?state=OPEN&pagelen={PL}&page=1",
    {"pagelen": PL, "size": 3, "page": 1, "values": prs[:2],
     "next": f"{API}{pbase}?state=OPEN&pagelen={PL}&page=2"}, "inv")
add(f"{pbase}?state=OPEN&pagelen={PL}&page=2",
    {"pagelen": PL, "size": 3, "page": 2, "values": prs[2:]}, "inv")

# Credential validation.
def user(who):
    return {"type": "user", "uuid": ACCT[who], "account_id": f"5f00:{who}",
            "display_name": who.title(), "nickname": who}
add("/2.0/user", user("sync"), "perms")
add("/2.0/user", user("owner"), "hooks")
add("/2.0/user", err("Unauthorized"), "inv", status=401, prov="inferred")

def access(admin):
    return {"pagelen": 100, "size": len(admin), "page": 1,
            "values": [{"type": "workspace_access", "administrator": a,
                        "workspace": {"type": "workspace_base", "uuid": WS[w], "slug": w}}
                       for w, a in admin.items()]}
add("/2.0/user/workspaces?pagelen=100&page=1", access({"acme": True, "beta": True}), "perms")
add("/2.0/user/workspaces?pagelen=100&page=1", access({"acme": True, "beta": False}), "hooks")

for ws in WS:
    perm_row = {"type": "repository_permission", "permission": "admin",
                "user": {"type": "user", "uuid": ACCT["sync"]},
                "repository": {"type": "repository", "uuid": R["app"]}}
    add(f"/2.0/workspaces/{enc(WS[ws])}/permissions/repositories?pagelen=1&page=1",
        {"pagelen": 1, "page": 1, "values": [perm_row]}, "perms")
    add(f"/2.0/repositories/{enc(WS[ws])}?pagelen=1&page=1",
        {"pagelen": 1, "page": 1, "values": []}, "inv")
add(f"/2.0/workspaces/{enc(WS['acme'])}/hooks?pagelen=1&page=1",
    {"pagelen": 1, "page": 1, "values": []}, "hooks")
add(f"/2.0/workspaces/{enc(WS['beta'])}/hooks?pagelen=1&page=1",
    err("You must be an owner of this workspace"), "hooks", status=403)

# Repo-centric permissions (slice 13-bbc-b). Effective rows [BC6]: group
# access is already folded in (alice reads `app` through a group; the row
# does not say so). `none` is a row, never a grant. `tools` (private) has no
# row at all: empty_effective. `lib` is public.
def prow(repo_name, ws, who, perm):
    return {"type": "repository_permission", "permission": perm,
            "user": {"type": "user", "uuid": ACCT[who], "nickname": who},
            "repository": {"type": "repository", "uuid": R[repo_name],
                           "full_name": f"{ws}/{repo_name}", "name": repo_name.title()}}

def perm_listing(ws, rows, suffix="", params="sort=repository.created_on&", label="perms"):
    base = f"/2.0/workspaces/{enc(WS[ws])}/permissions/repositories{suffix}"
    pages = [rows[i:i + L] for i in range(0, len(rows), L)] or [[]]
    for i, chunk in enumerate(pages, 1):
        body = {"pagelen": L, "size": len(rows), "page": i, "values": chunk}
        if i < len(pages):
            body["next"] = f"{API}{base}?pagelen={L}&{params}page={i + 1}"
        add(f"{base}?pagelen={L}&{params}page={i}", body, label)

perm_listing("acme", [prow("app", "acme", "sync", "admin"),
                      prow("app", "acme", "alice", "read"),
                      prow("app", "acme", "bob", "write"),
                      prow("app", "acme", "carol", "none"),
                      prow("lib", "acme", "dave", "read")])
perm_listing("beta", [prow("site", "beta", "alice", "read")])
perm_listing("acme", [prow("app", "acme", "sync", "admin"),
                      prow("app", "acme", "alice", "read"),
                      prow("app", "acme", "bob", "write")],
             suffix=f"/{enc(R['app'])}", params="")

# User-centric listings with each user's own OAuth token (slice 13-bbc-d):
# private repos only, no `role` (role=member would drop group access).
def user_listing(ws, rows, label):
    base = f"/2.0/repositories/{enc(WS[ws])}"
    q = "q=is_private%3Dtrue&"
    pages = [rows[i:i + L] for i in range(0, len(rows), L)] or [[]]
    for i, chunk in enumerate(pages, 1):
        body = {"pagelen": L, "size": len(rows), "page": i, "values": chunk}
        if i < len(pages):
            body["next"] = f"{API}{base}?{q}pagelen={L}&sort=created_on&page={i + 1}"
        add(f"{base}?{q}pagelen={L}&sort=created_on&page={i}", body, label)

add("/2.0/user", user("alice"), "alice")
add("/2.0/user", user("bob"), "bob")
user_listing("acme", [repo("app", "acme", "P1", True)], "alice")
user_listing("beta", [repo("site", "beta", "Q1", True)], "alice")
user_listing("acme", [], "bob")
user_listing("beta", [], "bob")

# Webhooks (slice 13-bbc-c): a workspace hook registered by the owner.
def hook(ws, active=True, secret_set=True, url="https://hooks.example.com/bbc/acme", events=None):
    return {"type": "webhook_subscription", "uuid": HOOK[ws], "url": url,
            "description": "lanternfish", "subject_type": "workspace",
            "active": active, "secret_set": secret_set,
            "events": events or ["repo:push", "repo:updated", "repo:transfer", "repo:created",
                                 "repo:deleted", "repo:imported", "project:updated"]}
add(f"/2.0/workspaces/{enc(WS['acme'])}/hooks", hook("acme"), "hooks", status=201, method="POST")
add(f"/2.0/workspaces/{enc(WS['acme'])}/hooks/{enc(HOOK['acme'])}", hook("acme"), "hooks")

print(json.dumps({"origin": API, "workspaces": WS, "repos": R, "projects": PROJ,
                  "accounts": ACCT, "hooks": HOOK, "exchanges": EX}, indent=1, sort_keys=True))

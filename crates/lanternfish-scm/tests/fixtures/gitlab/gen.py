# Regenerate: python3 -I gen.py > stand.json (from this directory).
# Synthesizes the GitLab stand fixture from the documented API shapes
# (docs.gitlab.com, read 2026-12-02; design docs/design/scm-gitlab.md GL§2)
# and ops/stand/seed-gitlab.sh. Not a capture: fixture-verified only.
#
# Stand part (expected.tsv rows): group `acme` (public, owned by root) holds
# core-api, web-app, shared-lib, ops-secrets, legacy (private), handbook,
# monorepo (internal) and oss-tool (public). Private groups core (alice, bob),
# web (carol, dave, frank) and contractors (erin, frank) hold Reporter (20);
# projects are shared with them at Reporter; dave is a direct Reporter on
# ops-secrets. root is an inherited Owner (50) everywhere.
#
# GitLab-only extras (fixture-only users and projects, GL§14.1): an external
# user (xavier), blocked/locked/deactivated/deleted accounts, a Planner and a
# Guest on a private project, a members-only repository on a public project,
# a disabled repository, an archived project, a project pending deletion, a
# custom-role row, expired and future-expiring memberships, a fork MR.
import json, sys
P = 3  # adapter page_size in tests
EX = []
def add(path, body, status=200, method="GET", sudo=None, headers=None):
    EX.append({"method": method, "path": path, "sudo": None if sudo is None else str(sudo),
               "status": status, "headers": headers or {}, "body": body})
def offset(path, items, total=True):
    sep = "&" if "?" in path else "?"
    pages = [items[i:i+P] for i in range(0, len(items), P)] + [[]]
    for i, p in enumerate(pages, 1):
        h = {"x-total": str(len(items)), "x-page": "1"} if total and i == 1 else {}
        add(f"{path}{sep}per_page={P}&page={i}", p, headers=h)
def keyset(filt, rows, sudo=None):
    pages = [rows[i:i+P] for i in range(0, len(rows), P)] + [[]]
    after = None
    for p in pages:
        path = f"/api/v4/projects?{filt}pagination=keyset&order_by=id&sort=asc&per_page={P}"
        if after is not None: path += f"&id_after={after}"
        # A Link header pointing elsewhere: the adapter must not follow it.
        h = {"link": "<https://evil.example.test/api/v4/projects?id_after=0>; rel=\"next\""} if p else {}
        add(path, p, sudo=sudo, headers=h)
        if p: after = p[-1]["id"]

ORIGIN = "http://gitlab.example.test:8929"
uid = {"root": 1, "alice": 2, "bob": 3, "carol": 4, "dave": 5, "erin": 6, "frank": 7,
       "xavier": 8, "mallory": 9, "lou": 10, "dee": 11, "lfsync": 50}
state = {"mallory": "blocked", "dee": "deactivated"}
def user(n, admin_view=True):
    u = {"id": uid[n], "username": n, "name": n, "state": state.get(n, "active"),
         "web_url": f"{ORIGIN}/{n}", "locked": n == "lou", "bot": False}
    if admin_view:
        u.update({"external": n == "xavier", "is_admin": n in ("root", "lfsync"), "is_auditor": False})
    return u
def member(n, level, expires=None, **extra):
    m = {"id": uid[n], "username": n, "name": n, "state": state.get(n, "active"),
         "access_level": level, "expires_at": expires, "web_url": f"{ORIGIN}/{n}"}
    m.update(extra); return m

projects = [  # id, name, visibility, repository_access_level, extra
    (101, "core-api", "private", "enabled", {}),
    (102, "web-app", "private", "enabled", {}),
    (103, "shared-lib", "private", "enabled", {}),
    (104, "ops-secrets", "private", "enabled", {}),
    (105, "legacy", "private", "enabled", {}),
    (106, "handbook", "internal", "enabled", {}),
    (107, "monorepo", "internal", "enabled", {}),
    (108, "oss-tool", "public", "enabled", {}),
    (109, "docs-site", "public", "private", {}),
    (110, "dark", "private", "disabled", {}),
    (111, "attic", "private", "enabled", {"archived": True}),
    (112, "doomed", "private", "enabled", {"marked_for_deletion_on": "2026-12-01"}),
    (113, "roles", "private", "enabled", {}),
    (114, "custom", "private", "enabled", {}),
    (115, "docs-int", "internal", "private", {}),
]
def project(pid, name, vis, ral, extra, single=False):
    p = {"id": pid, "name": name, "path": name, "path_with_namespace": f"acme/{name}",
         "visibility": vis, "repository_access_level": ral, "archived": False,
         "marked_for_deletion_on": None, "default_branch": "main", "empty_repo": False,
         "namespace": {"id": 20, "full_path": "acme", "kind": "group"},
         "updated_at": "2026-11-29T21:29:11.000Z", "last_activity_at": "2026-11-29T21:00:00.000Z",
         # Hostile URLs: never used (S7).
         "http_url_to_repo": f"https://evil.example.test/acme/{name}.git",
         "ssh_url_to_repo": f"git@evil.example.test:acme/{name}.git"}
    p.update(extra)
    if single and name == "attic": p["forked_from_project"] = {"id": 101}
    return p

R = 20
members = {
    "core-api": [member("alice", R), member("bob", R)],
    "web-app": [member("carol", R), member("dave", R), member("frank", R)],
    "shared-lib": [member("alice", R), member("bob", R), member("carol", R), member("dave", R), member("frank", R)],
    "ops-secrets": [member("dave", R)],
    "legacy": [], "handbook": [], "monorepo": [], "oss-tool": [],
    "docs-site": [member("alice", R), member("erin", 10)],
    "attic": [member("bob", 30)],
    "roles": [member("carol", 15), member("dave", 10), member("frank", 25), member("mallory", 30),
              member("alice", 30, "2020-01-01"), member("bob", 30, "2099-01-01"), member("xavier", R)],
    "custom": [member("erin", 10, member_role={"id": 7, "base_access_level": 10, "name": "code reader"})],
    # F7: an internal members-only repository; erin (not external) and
    # xavier (external) are Guests, carol a Reporter.
    "docs-int": [member("carol", R), member("erin", 10), member("xavier", 10)],
}

# Inventory (sync identity, no filter).
keyset("", [project(*p) for p in projects])
for p in projects:
    add(f"/api/v4/projects/{p[0]}", project(*p, single=True))
    if p[1] in members:
        offset(f"/api/v4/projects/{p[0]}/members/all", [member("root", 50)] + members[p[1]])
add("/api/v4/version", {"version": "19.6.2", "revision": "6f3e1d2a", "enterprise": False})

# Accounts (administrator's view), the Sudo echo, the Sudo listings.
for n in uid:
    add(f"/api/v4/users/{uid[n]}", user(n))
add("/api/v4/users/12", {"message": "404 User Not Found"}, status=404)
listed = {"alice": [101, 103, 109, 110], "bob": [101, 103, 111, 113], "carol": [102, 103, 113, 115],
          "dave": [102, 103, 104], "erin": [], "frank": [102, 103, 113], "xavier": [113]}
# F7: the listing at Guest (10) adds the memberships from 10 below T = 15.
guest_listed = {n: sorted(set(ids) | {"dave": {113}, "erin": {109, 114, 115}, "xavier": {115}}.get(n, set()))
                for n, ids in listed.items()}
byid = {p[0]: p for p in projects}
for n, ids in listed.items():
    add("/api/v4/user", user(n, admin_view=False), sudo=uid[n])
    rows = []
    for i in ids:
        r = project(*byid[i])
        r["visibility"] = "public"  # a user-scoped answer's attributes are never used
        rows.append(r)
    keyset("min_access_level=15&", rows, sudo=uid[n])
    rows = []
    for i in guest_listed[n]:
        r = project(*byid[i])
        r["visibility"] = "private"  # never used: the adapter's own read decides (F7)
        rows.append(r)
    keyset("min_access_level=10&", rows, sudo=uid[n])

# Sync identity: a dedicated administrator with no memberships (GL§11).
add("/api/v4/user", user("lfsync"))
add("/api/v4/user", user("lfsync"), sudo=50)
add("/api/v4/personal_access_tokens/self", {"id": 900, "name": "lanternfish", "revoked": False,
    "active": True, "scopes": ["read_api", "sudo", "read_repository"], "user_id": 50,
    "expires_at": "2099-01-01", "created_at": "2026-12-01T00:00:00.000Z"})
add("/api/v4/users/50/memberships?per_page=1&page=1", [])

# monorepo: refs (diagnostic) and open merge requests.
sha = lambda c: c * 40
offset("/api/v4/projects/107/repository/branches",
       [{"name": b, "commit": {"id": sha(c)}} for b, c in [("main", "a"), ("dev", "b"), ("secret", "c"), ("release/1.0", "d")]])
offset("/api/v4/projects/107/repository/tags",
       [{"name": "v0.9", "commit": {"id": sha("a")}}, {"name": "v1.0", "commit": {"id": sha("d")}}])
offset("/api/v4/projects/107/merge_requests?state=opened&order_by=updated_at&sort=desc", [
    {"iid": 1, "state": "opened", "source_branch": "dev", "source_project_id": 107, "target_project_id": 107,
     "updated_at": "2026-11-29T21:29:11.000Z"},
    {"iid": 2, "state": "opened", "source_branch": "feature/x", "source_project_id": 999, "target_project_id": 107},
    {"iid": 3, "state": "opened", "source_branch": "bad..name", "source_project_id": 107, "target_project_id": 107},
])

json.dump({"origin": ORIGIN,
           "note": "Synthesized from the documented GitLab API (read 2026-12-02) and ops/stand/seed-gitlab.sh; "
                   "not captured from a live instance. Projects 109-115 and users xavier, mallory, lou, dee, "
                   "lfsync and id 12 are fixture-only.",
           "exchanges": EX}, sys.stdout, indent=1, sort_keys=True)

# Regenerate: python3 -I gen.py > stand.json (from this directory).
#
# Synthesizes the Bitbucket DC stand fixture. NOT a capture: no licensed
# stand has run yet (ops/stand/seed-bitbucket.sh on lane/test-stand is a
# stub). The matrix follows that script's planned mapping and the shared
# ground truth ../gitea/expected.tsv (vendored from lane/test-stand ba309d3).
#
# Provenance of each shape (10.5 REST swagger [BD8], payload page [BD11]):
#   swagger-confirmed  paged envelope (values/start/isLastPage/nextPageStart),
#                      RestRepository, RestProject (type NORMAL|PERSONAL),
#                      RestPermittedUser, RestPermittedGroup, RestPermitted,
#                      RestDetailedUser, RestApplicationProperties,
#                      RestPullRequest(+Ref), RestMinimalRef,
#                      /repos?archived=ALL, /permissions/{users,groups},
#                      /permissions/{p}/all, /admin/groups/more-members
#   inferred           /admin/permissions/users entries (swagger types them
#                      as RestPermittedGroup; we use the user shape),
#                      /permissions/search body (swagger has no 200 schema),
#                      RestWebhook.id (absent from the swagger schema),
#                      statistics/summary fields lastSuccess/lastFailure/
#                      lastError (RestInvocationHistory is empty there),
#                      RestAccessToken.expiryDate (swagger has no expiry),
#                      X-AUSERID / X-AUSERNAME response headers naming the
#                      authenticated account (not in the swagger; widely
#                      observed on Bitbucket Server/DC responses)
# The opt-in stand test (tests/bbdc_live.rs) is what confirms the inferred
# shapes; until it has run, treat them as assumptions.
import json
L = 3  # adapter page_limit in tests
EX = []
API = "/rest/api/latest"

def add(path, body, status=200, method="GET", sudo=None, headers=None):
    EX.append({"method": method, "path": path, "sudo": sudo, "status": status,
               "headers": headers or {}, "body": body})

def paged(path, items, sudo=None, headers=None):
    # The adapter asks each later page one entry early (nextPageStart - 1)
    # and checks that it begins with the previous page's last entry.
    sep = "&" if "?" in path else "?"
    s = 0
    while True:
        chunk = items[s:s + L]
        last = s + L >= len(items)
        page = {"size": len(chunk), "limit": L, "start": s, "isLastPage": last, "values": chunk}
        if not last:
            page["nextPageStart"] = s + L
        add(f"{path}{sep}start={s}&limit={L}", page, sudo=sudo, headers=headers)
        if last:
            break
        s = s + L - 1

users = {"stadmin": 1, "alice": 2, "bob": 3, "carol": 4, "dave": 5, "erin": 6, "frank": 7, "gina": 8}
active = {u: u != "gina" for u in users}  # gina is deactivated (N2 evidence)
def user(u):
    return {"id": users[u], "name": u, "slug": u, "active": active[u], "type": "NORMAL",
            "displayName": u.title(), "emailAddress": f"{u}@example.test"}

def whoami(u):
    return {"X-AUSERID": str(users[u]), "X-AUSERNAME": u}

groups = {"core-devs": ["alice", "bob"], "web-devs": ["carol", "dave", "frank"],
          "stash-users": ["alice", "bob", "carol", "dave", "erin", "frank", "gina"]}

projects = {
    "ACME": {"id": 1, "key": "ACME", "name": "Acme", "public": False, "type": "NORMAL"},
    "ACMEINT": {"id": 2, "key": "ACMEINT", "name": "Acme internal", "public": False, "type": "NORMAL"},
    "~BOB": {"id": 3, "key": "~BOB", "name": "Bob", "public": False, "type": "PERSONAL"},
}
# name -> (id, project, extra fields, repo users, repo groups)
repos = {
    "core-api":    (101, "ACME", {}, [], [("core-devs", "REPO_READ")]),
    "web-app":     (102, "ACME", {}, [], [("web-devs", "REPO_WRITE")]),
    "shared-lib":  (103, "ACME", {}, [], [("core-devs", "REPO_READ"), ("web-devs", "REPO_READ")]),
    "ops-secrets": (104, "ACME", {}, [("dave", "REPO_WRITE")], []),
    "legacy":      (105, "ACME", {}, [], []),
    "handbook":    (106, "ACMEINT", {}, [], []),
    "monorepo":    (107, "ACMEINT", {}, [], []),
    "oss-tool":    (108, "ACME", {"public": True}, [], []),
    "attic":       (109, "ACME", {"archived": True}, [], [("core-devs", "REPO_READ")]),
    "offline-svc": (110, "ACME", {"state": "OFFLINE", "statusMessage": "Offline"}, [], [("core-devs", "REPO_READ")]),
}
repos["bob-fork"] = (111, "~BOB", {"origin": {"id": 101, "slug": "core-api"}}, [], [])
project_default = {"ACME": False, "ACMEINT": True, "~BOB": False}
admins = ["stadmin"]

def repo_obj(name):
    rid, pk, extra, _, _ = repos[name]
    r = {"id": rid, "slug": name, "name": name, "scmId": "git", "state": "AVAILABLE",
         "statusMessage": "Available", "forkable": True, "public": False, "archived": False,
         "project": projects[pk],
         # A response URL is never followed or used (S7).
         "links": {"clone": [{"href": f"https://evil.example.test/scm/{pk.lower()}/{name}.git", "name": "http"}],
                   "self": [{"href": "https://evil.example.test/x"}]}}
    r.update(extra)
    return r

order = sorted(repos, key=lambda n: repos[n][0])

def readers(name):
    """Host-evaluated read set for non-admin users (the stand's truth)."""
    rid, pk, extra, us, gs = repos[name]
    out = set(u for u, _ in us)
    for g, _ in gs:
        out |= set(groups[g])
    if project_default[pk] or extra.get("public"):
        out |= {u for u in users if active[u] and u != "stadmin"}
    if pk.startswith("~"):
        out.add(pk[1:].lower())
    return out

# Inventory (sync identity).
paged(f"{API}/repos?archived=ALL", [repo_obj(n) for n in order])
for n in order:
    rid, pk, *_ = repos[n]
    add(f"{API}/projects/{pk}/repos/{n}", repo_obj(n))

# Repo permissions.
for n in order:
    rid, pk, extra, us, gs = repos[n]
    base = f"{API}/projects/{pk}/repos/{n}/permissions"
    paged(f"{base}/users", [{"user": user(u), "permission": p} for u, p in us])
    paged(f"{base}/groups", [{"group": {"name": g}, "permission": p} for g, p in gs])
    search = [{"user": user(u), "permission": p} for u, p in us] + \
             [{"group": {"name": g}, "permission": p} for g, p in gs]
    add(f"{base}/search?permission=REPO_READ",
        {"size": len(search), "limit": 25, "start": 0, "isLastPage": True, "values": search})

# Project permissions.
for pk in projects:
    base = f"{API}/projects/{pk}/permissions"
    paged(f"{base}/users", [])
    paged(f"{base}/groups", [])
    add(f"{base}/PROJECT_READ/all", {"permitted": project_default[pk]})
    add(f"{base}/PROJECT_WRITE/all", {"permitted": False})

# Site accounts and global permissions.
paged(f"{API}/admin/users", [user(u) for u in users])
paged(f"{API}/admin/permissions/users", [{"user": user(u), "permission": "SYS_ADMIN"} for u in admins])
paged(f"{API}/admin/permissions/groups", [{"group": {"name": "stash-users"}, "permission": "LICENSED_USER"}])
for g, ms in groups.items():
    paged(f"{API}/admin/groups/more-members?context={g}", [user(m) for m in ms])

# User-centric listings with each user's own token (keyed by `sudo` = the
# replay label of the Authorization header; no Sudo header is sent).
for u in users:
    if u in ("stadmin", "gina"):
        continue
    mine = [repo_obj(n) for n in order if u in readers(n)]
    paged(f"{API}/repos?archived=ALL", mine, sudo=f"user:{u}", headers=whoami(u))

# Registration probes.
props = {"version": "10.2.1", "buildNumber": "10002001", "buildDate": "1730000000000",
         "displayName": "Bitbucket"}
add(f"{API}/application-properties", props)
for u in users:
    if u not in ("stadmin", "gina"):
        add(f"{API}/application-properties", props, sudo=f"user:{u}", headers=whoami(u))
add(f"{API}/admin/users?start=0&limit=1", {"size": 1, "limit": 1, "start": 0, "isLastPage": False,
    "nextPageStart": 1, "values": [user("stadmin")]})
paged("/rest/access-tokens/latest/users/stadmin",
      [{"id": "252973515069", "name": "lanternfish", "createdDate": "2026-11-01T00:00:00Z",
        "expiryDate": 4102444800000},
       {"id": "111", "name": "old", "createdDate": "2025-01-01T00:00:00Z"}])

# Webhooks (project ACME).
hook = lambda i, **kw: {"id": i, "name": "lanternfish", "active": kw.get("active", True),
    "url": kw.get("url", "https://lf.example.test/hooks/bbdc/t0k"),
    "events": kw.get("events", ["repo:refs_changed", "repo:modified"]),
    "configuration": {}, "scopeType": "project"}
add(f"{API}/projects/ACME/webhooks", hook(11), method="POST")
add(f"{API}/projects/ACME/webhooks/11", hook(11))
add(f"{API}/projects/ACME/webhooks/11/statistics/summary",
    {"lastSuccess": {"id": 1, "start": 1795900000000, "finish": 1795900000200},
     "lastFailure": {"id": 2, "start": 1795800000000, "finish": 1795800020000},
     "counts": {"successes": 9, "failures": 1, "errors": 0}})
add(f"{API}/projects/ACME/webhooks/12", hook(12))
add(f"{API}/projects/ACME/webhooks/12/statistics/summary",
    {"lastSuccess": {"id": 3, "start": 1795800000000, "finish": 1795800000200},
     "lastError": {"id": 4, "start": 1795900000000, "finish": 1795900020000}})
add(f"{API}/projects/ACME/webhooks/13", {"errors": [{"message": "No such webhook"}]}, status=404)
add(f"{API}/projects/ACME/webhooks/14", {"errors": [{"message": "forbidden"}]}, status=403)
add(f"{API}/projects/ACME/webhooks/15", hook(15, active=False))
add(f"{API}/projects/ACME/webhooks/16", hook(16))
add(f"{API}/projects/ACME/webhooks/16/statistics/summary", None, status=204)
add(f"{API}/projects/ACME/webhooks/17", hook(17, events=["repo:modified"]))

# Open PRs on core-api: one same-repo source, one from bob's fork.
def pr(i, src_repo, branch):
    return {"id": i, "state": "OPEN", "open": True, "updatedDate": 1795900000000 + i,
            "fromRef": {"id": f"refs/heads/{branch}", "displayId": branch, "type": "BRANCH",
                        "repository": {"id": src_repo, "slug": "x", "project": {"key": "ACME"}}},
            "toRef": {"id": "refs/heads/main", "displayId": "main", "type": "BRANCH",
                      "repository": {"id": 101, "slug": "core-api", "project": {"key": "ACME"}}}}
paged(f"{API}/projects/ACME/repos/core-api/pull-requests?state=OPEN",
      [pr(1, 101, "feature/login"), pr(2, 111, "bob/patch")])
add(f"{API}/projects/ACME/repos/core-api/default-branch",
    {"id": "refs/heads/main", "displayId": "main", "type": "BRANCH"})

print(json.dumps({"origin": "http://bbdc.example.test:7990",
                  "note": "synthesized from documented shapes; see gen.py header",
                  "exchanges": EX}, indent=1, sort_keys=True))

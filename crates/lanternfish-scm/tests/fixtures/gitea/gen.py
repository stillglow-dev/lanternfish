# Regenerate: python3 -I gen.py > stand.json (from this directory).
# Synthesizes the Gitea stand fixture from the documented API shapes and
# ops/stand/seed-gitea.sh (lane/test-stand ba309d3). Not a capture.
import json, sys
L = 3          # adapter page_limit in tests
SRV = 2        # server-side cap for /repos/search (shorter than L on purpose)
EX = []
def add(path, body, status=200, method="GET", sudo=None, headers=None):
    EX.append({"method": method, "path": path, "sudo": sudo, "status": status,
               "headers": headers or {}, "body": body})
def paged(path, items, per=L, total=False, sudo=None, repeat=False):
    sep = "&" if "?" in path else "?"
    if repeat:  # endpoint ignores paging: same list for every page
        add(f"{path}{sep}page=1&limit={L}", items, sudo=sudo)
        if items: add(f"{path}{sep}page=2&limit={L}", items, sudo=sudo)
        return
    pages = [items[i:i+per] for i in range(0, len(items), per)] + [[]]
    for i, p in enumerate(pages, 1):
        h = {"x-total-count": str(len(items))} if total and i == 1 else {}
        add(f"{path}{sep}page={i}&limit={L}", p, sudo=sudo, headers=h)

users = {"stadmin": 1, "alice": 2, "bob": 3, "carol": 4, "dave": 5, "erin": 6, "frank": 7}
def user(l): return {"id": users[l], "login": l, "is_admin": l == "stadmin", "restricted": False,
                     "visibility": "public", "email": f"{l}@example.test"}
orgs = {"acme": {"id": 10, "username": "acme", "visibility": "limited"},
        "acme-oss": {"id": 11, "username": "acme-oss", "visibility": "public"}}
names = ["core-api", "web-app", "shared-lib", "ops-secrets", "legacy", "handbook", "monorepo", "oss-tool"]
rid = {n: 101 + i for i, n in enumerate(names)}
def owner(n): return "acme-oss" if n == "oss-tool" else "acme"
def repo(n, perms=None):
    o = owner(n)
    r = {"id": rid[n], "name": n, "full_name": f"{o}/{n}",
         "owner": {"id": orgs[o]["id"], "login": o, "visibility": orgs[o]["visibility"]},
         "private": n not in ("handbook", "monorepo", "oss-tool"),
         "archived": False, "fork": False, "parent": None, "empty": False,
         "default_branch": "main", "updated_at": "2026-11-29T15:29:11-06:00",
         # Hostile-looking clone URL: the adapter must ignore it.
         "clone_url": f"https://evil.example.test/{o}/{n}.git",
         "permissions": perms or {"admin": True, "push": True, "pull": True}}
    if n == "handbook": r["internal"] = True
    return r
CODE = {"repo.code": "read", "repo.issues": "read", "repo.pulls": "read", "repo.releases": "read", "repo.wiki": "read"}
def team(i, name, perm, units_map, all_repos=False):
    return {"id": i, "name": name, "permission": perm, "units": list(units_map),
            "units_map": units_map, "includes_all_repositories": all_repos}
owners_acme = team(1, "Owners", "owner", {k: "admin" for k in CODE}, True)
core, web, contractors = team(2, "core", "read", CODE), team(3, "web", "read", CODE), team(4, "contractors", "read", CODE)
# Fixture-only decoy (not in the stand): covers every repo but has no code unit.
issues_only = team(6, "issues-only", "read", {"repo.code": "none", "repo.issues": "read"}, True)
owners_oss = team(5, "Owners", "owner", {k: "admin" for k in CODE}, True)
members = {1: ["stadmin"], 2: ["alice", "bob"], 3: ["carol", "dave", "frank"], 4: ["erin", "frank"],
           5: ["stadmin"], 6: ["erin"]}
repo_teams = {"core-api": [core], "web-app": [web], "shared-lib": [core, web]}
collabs = {"ops-secrets": ["dave"]}

items = [repo(n) for n in names]
pages = [items[i:i+SRV] for i in range(0, len(items), SRV)] + [[]]
for i, p in enumerate(pages, 1):
    add(f"/api/v1/repos/search?sort=id&order=asc&page={i}&limit={L}", {"ok": True, "data": p},
        headers={"x-total-count": "8"} if i == 1 else {})
paged("/api/v1/admin/users", [user(u) for u in users], total=True)
for n in names:
    add(f"/api/v1/repositories/{rid[n]}", repo(n))
    base = f"/api/v1/repos/{owner(n)}/{n}"
    paged(f"{base}/collaborators", [user(u) for u in collabs.get(n, [])])
    paged(f"{base}/teams", repo_teams.get(n, []), repeat=True)
for o, ts in {"acme": [owners_acme, core, web, contractors, issues_only], "acme-oss": [owners_oss]}.items():
    add(f"/api/v1/orgs/{o}", orgs[o])
    paged(f"/api/v1/orgs/{o}/teams", ts)
for t, ms in members.items():
    paged(f"/api/v1/teams/{t}/members", [user(m) for m in ms])

readers = {"core-api": ["alice", "bob"], "web-app": ["carol", "dave", "frank"],
           "shared-lib": ["alice", "bob", "carol", "dave", "frank"], "ops-secrets": ["dave"], "legacy": [],
           "handbook": "*", "oss-tool": "*", "monorepo": "*"}
for u in ["alice", "bob", "carol", "dave", "erin", "frank"]:
    vis = [repo(n) for n in names if readers[n] == "*" or u in readers[n]]
    if u == "carol":  # visible without the code unit: must not be granted
        vis.append(repo("legacy", {"admin": False, "push": False, "pull": False}))
    add(f"/api/v1/repos/search?sort=id&order=asc&page=1&limit={L}", {"ok": True, "data": vis}, sudo=u)
    add(f"/api/v1/repos/search?sort=id&order=asc&page=2&limit={L}", {"ok": True, "data": []}, sudo=u)

mono = "/api/v1/repos/acme/monorepo"
sha = lambda c: c * 40
paged(f"{mono}/branches", [{"name": b, "commit": {"id": sha(c)}} for b, c in
                            [("main", "a"), ("dev", "b"), ("secret", "c"), ("release/1.0", "d")]])
paged(f"{mono}/tags", [{"name": "v0.9", "id": sha("e"), "commit": {"sha": sha("a")}},
                       {"name": "v1.0", "id": sha("f"), "commit": {"sha": sha("d")}}])
paged(f"{mono}/pulls?state=open", [
    {"number": 1, "head": {"ref": "dev", "repo": {"id": rid["monorepo"]}}, "base": {"ref": "main", "repo": {"id": rid["monorepo"]}},
     "updated_at": "2026-11-29T21:29:11Z"},
    {"number": 2, "head": {"ref": "feature/x", "repo": {"id": 999}}, "base": {"ref": "main", "repo": {"id": rid["monorepo"]}}}])
hook = {"id": 42, "type": "gitea", "active": True, "events": ["push", "create", "delete", "repository", "pull_request"],
        "config": {"url": "https://lf.example.test/hooks/gitea/tok", "content_type": "json"}}
add(f"{mono}/hooks", hook, status=201, method="POST")
add(f"{mono}/hooks/42", hook)
add("/api/v1/user", user("stadmin"))
add("/api/v1/user", user("stadmin"), sudo="stadmin")
add("/api/v1/admin/users?page=1&limit=1", [user("stadmin")])
# A private user-owned repo (not in the stand / expected.tsv).
add("/api/v1/repositories/201", {"id": 201, "name": "scratch", "full_name": "alice/scratch",
    "owner": {"id": 2, "login": "alice", "visibility": "public"}, "private": True,
    "default_branch": "main", "permissions": {"admin": True, "push": True, "pull": True}})
add("/api/v1/orgs/alice", {"message": "GetOrgByName"}, status=404)
paged("/api/v1/repos/alice/scratch/collaborators", [user("bob")])
json.dump({"origin": "http://gitea.example.test:3000",
           "note": "Synthesized from the documented Gitea API and ops/stand/seed-gitea.sh "
                   "(lane/test-stand ba309d3); not captured from a live instance. "
                   "Team 6 (issues-only), carol's pull=false legacy entry and repo 201 (alice/scratch) are fixture-only.",
           "exchanges": EX}, sys.stdout, indent=1, sort_keys=True)

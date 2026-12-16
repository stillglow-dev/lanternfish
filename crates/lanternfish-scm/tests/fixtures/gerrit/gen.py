# Regenerate: python3 -I gen.py > stand.json (from this directory).
#
# Synthesizes the Gerrit stand fixture. NOT a capture: the stand box is
# busy with P1 measurements, so nothing was recorded from it. The ACL
# mirrors ops/stand/seed-gerrit.sh on lane/test-stand (5d2a6aa) plus the
# 3.15 default All-Projects sections the seed leaves in place
# (refs/meta/config exclusive read, refs/for/*), and two extra projects
# for listing states (frozen = READ_ONLY, vault = HIDDEN).
#
# Shapes follow the Gerrit REST documentation entities: ProjectInfo
# (map keyed by name, _more_projects on the last entry), ProjectAccessInfo
# (revision, inherits_from, local), AccessSectionInfo / PermissionInfo /
# PermissionRuleInfo, AccessCheckInfo (status, message), AccountInfo,
# AuthTokenInfo, capabilities map. Every body carries the )]}' prefix.
#
# check.access answers come from a small evaluator of Gerrit's documented
# read semantics (BLOCK anywhere in the chain wins unless the same section
# ALLOWs; otherwise, per group, the most specific section of the closest
# project with a rule for that group decides; an exclusive section hides
# less specific ones). The evaluator is checked here against the shared
# ground truth ../gitea/expected.tsv; the Rust test then compares what the
# adapter derives for EVERY indexed ref against that same file, so a class
# that merges refs with different answers shows up as a mismatch.
import json, sys, urllib.parse

L = 3  # adapter page_limit in tests
ADMIN_ID = 1000000
USERS = ["alice", "bob", "carol", "dave", "erin", "frank"]
IDS = {u: 1000001 + i for i, u in enumerate(USERS)}
REG, ANON = "global:Registered-Users", "global:Anonymous-Users"
OWNERS = "global:Project-Owners"
G = {  # group uuid -> members
    "adm0000000000000000000000000000000000001": ["admin"],
    "core000000000000000000000000000000000002": ["alice", "bob"],
    "web0000000000000000000000000000000000003": ["carol", "dave", "frank"],
    "con0000000000000000000000000000000000004": ["erin", "frank"],
    "dav0000000000000000000000000000000000005": ["dave"],
}
ADM, CORE, WEB, CON, DAVE = list(G)

def groups_of(u):
    return {REG, ANON} | {g for g, m in G.items() if u in m}

def rules(*pairs):  # (group, action)
    return {"permissions": {"read": {"rules": {g: {"action": a} for g, a in pairs}}}}

def private(*allow):
    return {"refs/*": rules((REG, "DENY"), (ADM, "ALLOW"), *[(g, "ALLOW") for g in allow])}

ACL = {  # project -> (parent, revision, local)
    "All-Projects": (None, "a" * 40, {
        "refs/*": rules((REG, "ALLOW"), (ADM, "ALLOW")),
        "refs/meta/config": {"permissions": {"read": {"exclusive": True, "rules": {
            ADM: {"action": "ALLOW"}, OWNERS: {"action": "ALLOW"}}}}},
        "refs/for/*": {"permissions": {"push": {"rules": {REG: {"action": "ALLOW"}}}}},
        "refs/meta/version": {"permissions": {}},
    }),
    "core-api": ("All-Projects", "c1" * 20, private(CORE)),
    "web-app": ("All-Projects", "c2" * 20, private(WEB)),
    "shared-lib": ("All-Projects", "c3" * 20, private(CORE, WEB)),
    "ops-secrets": ("All-Projects", "c4" * 20, private(DAVE)),
    "legacy": ("All-Projects", "c5" * 20, private()),
    "handbook": ("All-Projects", "c6" * 20, {}),
    "oss-tool": ("All-Projects", "c7" * 20, {"refs/*": rules((ANON, "ALLOW"))}),
    "monorepo": ("All-Projects", "c8" * 20, {
        "refs/heads/secret": rules((CON, "DENY")),
        "refs/heads/release/*": rules((CON, "BLOCK")),
    }),
    "monorepo-child": ("monorepo", "c9" * 20, {
        "refs/heads/release/*": rules((CON, "ALLOW")),
    }),
    "frozen": ("All-Projects", "ca" * 20, {}),
    # Fixture-only: an exclusive read on an indexed namespace cuts the
    # inherited Registered-Users read for refs/heads/restricted/*.
    "restricted": ("All-Projects", "cb" * 20, {
        "refs/heads/restricted/*": {"permissions": {"read": {"exclusive": True, "rules": {
            CORE: {"action": "ALLOW"}}}}},
    }),
}
STATES = {"ACTIVE": ["All-Projects", "All-Users", "core-api", "handbook", "legacy", "monorepo",
                     "monorepo-child", "ops-secrets", "oss-tool", "restricted", "shared-lib",
                     "web-app"],
          "READ_ONLY": ["frozen"], "HIDDEN": ["vault"]}

# Indexed refs (ops/stand/make-repos.sh). Commits: M main tip (every
# branch forks from it), one tip per other branch. Tags peel to a commit.
def oid(tag, i):
    return f"{tag:x}{i:02x}".ljust(40, "0")
REFS, REACH = {}, []
for n, name in enumerate(["core-api", "web-app", "shared-lib", "ops-secrets", "legacy",
                          "handbook", "oss-tool", "frozen"]):
    m, d, f = oid(n + 1, 1), oid(n + 1, 2), oid(n + 1, 3)
    REFS[name] = [("refs/heads/main", m, None), ("refs/heads/dev", d, None),
                  ("refs/heads/feature/x", f, None),
                  ("refs/tags/v0.1", oid(n + 1, 9), m), ("refs/tags/v0.2-dev", d, None)]
    REACH += [(m, d), (m, f)]
m, x = oid(12, 1), oid(12, 2)
REFS["restricted"] = [("refs/heads/main", m, None), ("refs/heads/restricted/x", x, None),
                      ("refs/tags/v-main", oid(12, 8), m), ("refs/tags/v-r", x, None)]
REACH += [(m, x)]
for n, name in [(10, "monorepo"), (11, "monorepo-child")]:
    m, d, s, r = (oid(n, i) for i in (1, 2, 3, 4))
    REFS[name] = [("refs/heads/main", m, None), ("refs/heads/dev", d, None),
                  ("refs/heads/secret", s, None), ("refs/heads/release/1.0", r, None),
                  ("refs/tags/v0.9", oid(n, 8), m), ("refs/tags/v1.0", oid(n, 9), r)]
    REACH += [(m, d), (m, s), (m, r)]

def chain(p):
    out = []
    while p:
        out.append(p)
        p = ACL[p][0]
    return out

def matches(pat, ref):
    return ref.startswith(pat[:-1]) and len(ref) > len(pat) - 1 if pat.endswith("/*") else pat == ref

def can_read(p, ref, user):
    if user == "admin":
        return True
    gs = groups_of(user)
    secs = []  # (specificity, depth, project, pattern, perm)
    for depth, x in enumerate(chain(p)):
        for pat, sec in ACL[x][2].items():
            perm = sec["permissions"].get("read")
            if perm is not None and matches(pat, ref):
                spec = 10**6 if not pat.endswith("*") else len(pat)
                secs.append((-spec, depth, x, pat, perm))
    secs.sort()
    for _, _, _, _, perm in secs:  # BLOCK, unless ALLOWed in the same section
        r = perm["rules"]
        if any(r.get(g, {}).get("action") == "BLOCK" for g in gs) and \
                not any(r.get(g, {}).get("action") == "ALLOW" for g in gs):
            return False
    for g in gs:
        for _, _, _, _, perm in secs:
            a = perm["rules"].get(g, {}).get("action")
            if a == "ALLOW":
                return True
            if a in ("DENY", "BLOCK"):
                break
            if perm.get("exclusive"):
                break
    return False

# Self-check of the evaluator against the shared ground truth.
truth = {}
for line in open("../gitea/expected.tsv"):
    if line.startswith("#") or not line.strip():
        continue
    hosts, repo, ref, readers = line.rstrip("\n").split("\t")
    if not ({"all", "gerrit"} & set(hosts.split(","))):
        continue
    truth[(repo, ref)] = set() if readers == "-" else set(readers.split(","))
for (repo, ref), want in truth.items():
    refs = [r for r, _, _ in REFS[repo]] if ref == "*" else [ref]
    for r in refs:
        want_r = truth.get((repo, r), truth[(repo, "*")]) if ref == "*" else want
        got = {u for u in USERS if can_read(repo, r, u)}
        if r.startswith("refs/tags/"):
            # Tag visibility follows reachability (ls-remote), which
            # check.access does not model; the Rust test checks tags.
            continue
        assert got == want_r - {"anonymous"}, (repo, r, got, want_r)

EX = []
def add(path, body, status=200, runas=None, raw=None):
    EX.append({"method": "GET", "path": path, "runas": runas, "status": status,
               "raw": raw if raw is not None else ")]}'\n" + json.dumps(body, sort_keys=True)})

enc = lambda s: urllib.parse.quote(s, safe="-._~")
for state, names in STATES.items():
    for start in range(len(names)):
        chunk = names[start:start + L]
        body = {}
        for i, n in enumerate(chunk):
            e = {"id": enc(n), "name": n, "state": state}
            if n not in ("All-Projects", "All-Users", "vault"):
                e["parent"] = ACL[n][0]
            if i == len(chunk) - 1 and start + L < len(names):
                e["_more_projects"] = True
            body[n] = e
        add(f"/a/projects/?type=CODE&n={L}&S={start}&state={state}", body)
add("/a/accounts/self", {"_account_id": ADMIN_ID, "username": "admin"})
add("/a/accounts/self/capabilities", {"administrateServer": True, "viewAccess": True,
                                      "streamEvents": True, "accessDatabase": True})
add("/a/config/server/version", "3.15.0-2")
add(f"/a/accounts/{ADMIN_ID}/tokens", [{"id": "lanternfish", "expiration": "2027-06-01 00:00:00.000000000"}])
for p, (parent, rev, local) in ACL.items():
    body = {"revision": rev, "local": local}
    if parent:
        body["inherits_from"] = {"id": enc(parent), "name": parent}
    add(f"/a/projects/{enc(p)}/access", body)
    if p == "All-Projects":
        continue
    add(f"/a/projects/{enc(p)}", {"id": enc(p), "name": p, "parent": parent,
                                  "state": "READ_ONLY" if p == "frozen" else "ACTIVE"})
    # Project-level self check, then per ref for the sync account and users.
    add(f"/a/projects/{enc(p)}/check.access?account={ADMIN_ID}", {"status": 200})
    for ref, _, _ in REFS[p]:
        for u, acct in [("admin", ADMIN_ID)] + [(u, IDS[u]) for u in USERS]:
            ok = can_read(p, ref, u)
            add(f"/a/projects/{enc(p)}/check.access?account={acct}&perm=read&ref={enc(ref)}",
                {"status": 200} if ok else {"status": 403, "message": f"user {acct} cannot read {ref}"})
# HIDDEN on 3.15: a direct GET is 404 (not found or not visible [GR2]).
add("/a/projects/vault", None, status=404, raw="Not found: vault")
add("/a/projects/vault/access", None, status=404, raw="Not found: vault")

# Ground truth for the fixture-only projects (not in expected.tsv): a
# branch by the evaluator; a tag by reachability (readers of any indexed
# branch containing it) intersected with its own read rule.
def reaches(tag_commit, tip):
    return tag_commit == tip or (tag_commit, tip) in REACH
EXTRA = {}
for p in ["frozen", "restricted"]:
    heads = [(r, o) for r, o, _ in REFS[p] if r.startswith("refs/heads/")]
    EXTRA[p] = {}
    for r, o, pe in REFS[p]:
        if r.startswith("refs/heads/"):
            who = {u for u in USERS if can_read(p, r, u)}
        else:
            c = pe or o
            who = {u for u in USERS if can_read(p, r, u)
                   and any(reaches(c, t) and can_read(p, b, u) for b, t in heads)}
        EXTRA[p][r] = sorted(who)
assert EXTRA["restricted"]["refs/heads/restricted/x"] == ["alice", "bob"]
assert EXTRA["restricted"]["refs/tags/v-r"] == ["alice", "bob"]
assert len(EXTRA["restricted"]["refs/tags/v-main"]) == 6

json.dump({"truth_extra": EXTRA, "origin": "http://gerrit.example.test:8080", "admin": ADMIN_ID, "accounts": IDS,
           "refs": {p: [{"name": n, "oid": o, "peeled": pe} for n, o, pe in r] for p, r in REFS.items()},
           "reach": REACH, "exchanges": EX}, sys.stdout, indent=1, sort_keys=True)
sys.stdout.write("\n")

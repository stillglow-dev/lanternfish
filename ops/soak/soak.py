#!/usr/bin/env python3
"""Soak run: the daemon (sync + index) and a serve-only replica (the
server) on one data_dir, fed by local git repositories that a writer keeps
changing, queried by readers whose every answer is checked.

Everything is local: the repositories are bare repos under --work served by
`git daemon` on 127.0.0.1, both listeners bind 127.0.0.1 on a free port, and
nothing else is contacted. Standard library only.

Checks on every answer (search_code, mode matches, k null, refs/**):
  - correctness: the answer's snapshot is pinned; list_repos and list_refs
    at that snapshot give every visible (repo, ref, indexed commit); `git
    grep` at each of those commits is the naive truth. complete=true must
    equal the truth exactly (a missing line is a false negative); an
    incomplete answer must be a subset of the truth and say why (skipped).
    Every row's indexed_commit must equal list_refs' commit for its ref.
  - leaks: bob reads only pub-docs, alpha-svc and beta-lib. His answers
    (search_code, list_repos, list_refs) must never name another repo, and
    no text of his may contain a token only a hidden repo carries.
Tracked every --sample-s seconds: RSS and open descriptors of both
processes, index directory size and entry count, generation, query latency
percentiles, warn/error/panic log lines. A wall-clock gap longer than 3
samples (the machine slept) is recorded and not counted as run time.

Usage (release binaries; see ops/soak/README.md):
  python3 ops/soak/soak.py --bin target/release/lanternfish-daemon \
      --work /path/to/scratch/soak --minutes 75
The daemon's per-principal in-flight caps ([serve.in_flight]) are set to
at least --readers, so no call is refused as overloaded; a 429 is counted
(http_429_overloaded) and is a failure (overloaded).
Exit status 0 only if there was no wrong answer, no leak, no overloaded
refusal and no panic.
"""

import argparse
import collections
import json
import os
import random
import re
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

# ---------------------------------------------------------------- setup

REPOS = ["pub-docs", "alpha-svc", "beta-lib", "gamma-secret", "delta-secret", "omega-ephemeral"]
PUBLIC = {"pub-docs"}
BOB_GRANTS = {"alpha-svc", "beta-lib"}
EPHEMERAL = "omega-ephemeral"  # disappears from and reappears at the host
HIDDEN_FROM_BOB = [r for r in REPOS if r not in PUBLIC | BOB_GRANTS]
TOKENS = {"alice": "soak-alice-token-5d1c", "bob": "soak-bob-token-91e7"}
WORDS = ["w%03d" % i for i in range(200)] + ["Alpha", "alpha", "ALPHA", "beta", "naive", "x.y"]
DIRS = ["", "src/", "src/deep/", "docs/", "lib/x/"]
EXTS = [".rs", ".go", ".py", ".md", ".txt"]


def tok(repo):
    """A token only `repo` ever contains."""
    return "tok_" + repo.replace("-", "_")


GIT_ENV = dict(
    os.environ,
    GIT_AUTHOR_NAME="soak",
    GIT_AUTHOR_EMAIL="soak@example.test",
    GIT_COMMITTER_NAME="soak",
    GIT_COMMITTER_EMAIL="soak@example.test",
    GIT_CONFIG_NOSYSTEM="1",
    LC_ALL="C",
)


def git(cwd, *args, check=True, inp=None):
    r = subprocess.run(["git", "-c", "gc.auto=0", "-c", "commit.gpgsign=false", *args], cwd=cwd,
                       env=GIT_ENV, input=inp, capture_output=True)
    if check and r.returncode != 0:
        raise RuntimeError("git %s: %s" % (args, r.stderr.decode(errors="replace")))
    return r.stdout.decode(errors="surrogateescape")


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


class World:
    """Paths of one soak run."""

    def __init__(self, work):
        self.work = os.path.abspath(work)
        self.remotes = os.path.join(self.work, "remotes")
        self.graveyard = os.path.join(self.work, "graveyard")
        self.clones = os.path.join(self.work, "clones")
        self.data = os.path.join(self.work, "data")
        self.logs = os.path.join(self.work, "logs")

    def remote(self, repo):
        live = os.path.join(self.remotes, repo + ".git")
        return live if os.path.isdir(live) else os.path.join(self.graveyard, repo + ".git")


def setup(w, bin_path, rng):
    if os.path.exists(w.work):
        raise SystemExit("refusing to reuse %s; delete it first" % w.work)
    for d in (w.remotes, w.graveyard, w.clones, w.logs):
        os.makedirs(d)
    os.makedirs(w.data, mode=0o700)
    for repo in REPOS:
        bare = os.path.join(w.remotes, repo + ".git")
        git(w.work, "init", "-q", "--bare", "-b", "main", bare)
        git(bare, "config", "gc.auto", "0")
        git(bare, "config", "core.logAllRefUpdates", "always")
        git(bare, "config", "gc.reflogExpire", "never")
        git(bare, "config", "gc.reflogExpireUnreachable", "never")
        clone = os.path.join(w.clones, repo)
        git(w.work, "clone", "-q", bare, clone)
        git(clone, "checkout", "-q", "-b", "main")
        for _ in range(4):
            write_file(clone, random_path(rng), repo, rng)
        git(clone, "add", "-A")
        git(clone, "commit", "-qm", "seed")
        git(clone, "push", "-q", "origin", "main")
    port = free_port()
    gitd = subprocess.Popen(
        ["git", "daemon", "--reuseaddr", "--export-all", "--base-path=" + w.remotes,
         "--listen=127.0.0.1", "--port=%d" % port, w.remotes],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        start_new_session=True)
    for _ in range(200):
        try:
            socket.create_connection(("127.0.0.1", port), 0.2).close()
            break
        except OSError:
            time.sleep(0.05)
    tokens = []
    for who, t in TOKENS.items():
        h = subprocess.run([bin_path, "token-hash"], input=t.encode(), capture_output=True,
                           check=True).stdout.decode().strip()
        tokens.append({"blake3": h, "principal": {"id": who, "display": who + "@example.test"}})
    tpath = os.path.join(w.work, "tokens.json")
    with open(os.open(tpath, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
        json.dump({"tokens": tokens}, f)
    url = lambda r: "git://127.0.0.1:%d/%s.git" % (port, r)  # noqa: E731
    # [serve.in_flight]: each reader makes one call at a time, as alice or
    # bob at random, so one principal has at most --readers calls of each
    # class running. Caps of at least that mean no answer is refused and
    # every one is checked; a 429 is then a failure (Reader.refused).
    base = """
data_dir = "{data}"
roles = {roles}

[serve]
listen = "127.0.0.1:0"
watch_current_s = 1

[serve.in_flight]
interactive = {in_flight_interactive}
batch = {in_flight_batch}

[ops]
listen = "127.0.0.1:0"

[auth]
mode = "static"
static_tokens = "{tokens}"

[perms]
repo_sweep_interval_s = 5
view_cache_ttl_s = 1

[sync]
min_interval_s = 1
max_interval_s = 3

[index]
debounce_ms = 200
max_delay_s = 2
disk_floor_gb = 0

[index.compact]
min_interval_s = {compact_min}

[[host]]
id = "local"
kind = "plain_git"
display = "local"
base_url = "git://127.0.0.1"
allow_insecure_git_protocol = true

[[principal]]
id = "alice"

[[principal]]
id = "bob"
"""
    for repo in REPOS:
        vis = "public" if repo in PUBLIC else "private"
        base += '\n[[host.repo]]\npath = "%s"\nurl = "%s"\nvisibility = "%s"\n' % (repo, url(repo), vis)
    for repo in REPOS:
        if repo in PUBLIC:
            continue
        who = ["alice"] + (["bob"] if repo in BOB_GRANTS else [])
        base += '\n[[grant]]\nhost = "local"\nrepo = "%s"\nprincipals = %s\n' % (url(repo), json.dumps(who))
    cfgs = {}
    for name, roles in (("daemon", '["sync", "index"]'), ("server", '["serve"]')):
        p = os.path.join(w.work, name + ".toml")
        with open(p, "w") as f:
            f.write(base.format(data=w.data, tokens=tpath, roles=roles, compact_min=w.compact_min,
                                in_flight_interactive=max(16, w.readers),
                                in_flight_batch=max(2, w.readers)))
        cfgs[name] = p
    return gitd, cfgs


# --------------------------------------------------------------- writer

def random_path(rng):
    return rng.choice(DIRS) + "f%02d" % rng.randrange(40) + rng.choice(EXTS)


def random_line(repo, rng):
    ws = [rng.choice(WORDS) for _ in range(rng.randrange(1, 7))]
    if rng.random() < 0.3:
        ws.insert(rng.randrange(len(ws) + 1), tok(repo))
    return " ".join(ws)


def write_file(clone, path, repo, rng):
    full = os.path.join(clone, path)
    os.makedirs(os.path.dirname(full), exist_ok=True)
    with open(full, "w") as f:
        for _ in range(rng.randrange(1, 30)):
            f.write(random_line(repo, rng) + "\n")


def tracked(clone):
    return [p for p in git(clone, "ls-files").splitlines() if p]


class Writer(threading.Thread):
    def __init__(self, w, rng, stop, stats, delay):
        super().__init__(daemon=True)
        self.w, self.rng, self.stop, self.stats, self.delay = w, rng, stop, stats, delay

    def run(self):
        while not self.stop.is_set():
            try:
                self.step()
            except Exception as e:  # a writer failure is a harness bug: record it
                self.stats["writer_errors"] += 1
                self.stats["last_writer_error"] = str(e)[:300]
            self.stop.wait(self.rng.uniform(*self.delay))

    def step(self):
        rng, w = self.rng, self.w
        if rng.random() < 0.02:
            live = os.path.join(w.remotes, EPHEMERAL + ".git")
            dead = os.path.join(w.graveyard, EPHEMERAL + ".git")
            if os.path.isdir(live):
                os.rename(live, dead)
                self.stats["op_disappear"] += 1
            else:
                os.rename(dead, live)
                self.stats["op_appear"] += 1
            return
        repo = rng.choice(REPOS)
        if not os.path.isdir(os.path.join(w.remotes, repo + ".git")):
            return
        clone = os.path.join(w.clones, repo)
        branches = [b.strip() for b in git(clone, "for-each-ref", "--format=%(refname:short)",
                                            "refs/heads").splitlines() if b.strip()]
        op = rng.choices(["add", "edit", "delete", "rename", "force", "branch", "unbranch"],
                         [30, 30, 10, 10, 6, 7, 7])[0]
        if op == "branch" and len(branches) < 5:
            name = "feature/b%d" % rng.randrange(1000)
            if name not in branches:
                git(clone, "branch", name, rng.choice(branches))
                git(clone, "push", "-q", "origin", name)
            self.stats["op_branch"] += 1
            return
        if op == "unbranch":
            extra = [b for b in branches if b != "main"]
            if extra:
                b = rng.choice(extra)
                git(clone, "checkout", "-q", "main")
                git(clone, "branch", "-q", "-D", b)
                git(clone, "push", "-q", "origin", "--delete", b)
            self.stats["op_unbranch"] += 1
            return
        b = rng.choice(branches)
        git(clone, "checkout", "-q", b)
        files = tracked(clone)
        if op == "force" and len(git(clone, "rev-list", "--max-count=2", "HEAD").split()) == 2:
            git(clone, "reset", "-q", "--hard", "HEAD~1")
            write_file(clone, random_path(rng), repo, rng)
        elif op == "delete" and len(files) > 1:
            git(clone, "rm", "-q", rng.choice(files))
        elif op == "rename" and files:
            src, dst = rng.choice(files), random_path(rng)
            if dst not in files:
                os.makedirs(os.path.join(clone, os.path.dirname(dst)), exist_ok=True)
                git(clone, "mv", src, dst)
        elif op == "edit" and files:
            p = os.path.join(clone, rng.choice(files))
            with open(p) as f:
                lines = f.read().splitlines()
            for _ in range(rng.randrange(1, 4)):
                k = rng.randrange(len(lines) + 1)
                if lines and rng.random() < 0.4:
                    lines.pop(min(k, len(lines) - 1))
                else:
                    lines.insert(k, random_line(repo, rng))
            with open(p, "w") as f:
                f.write("".join(l + "\n" for l in lines))
        else:
            op = "add"
            write_file(clone, random_path(rng), repo, rng)
        git(clone, "add", "-A")
        if git(clone, "status", "--porcelain").strip():
            git(clone, "commit", "-qm", op)
        git(clone, "push", "-q", "--force", "origin", b)
        self.stats["op_" + op] += 1


# --------------------------------------------------------------- daemon

class Proc:
    def __init__(self, name, bin_path, cfg, logs):
        self.name = name
        self.query = None
        self.ops = None
        self.generation = None
        self.counts = collections.Counter()
        self.log = open(os.path.join(logs, name + ".log"), "w")
        self.p = subprocess.Popen([bin_path, "run", "--config", cfg], stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for raw in self.p.stderr:
            line = raw.decode(errors="replace")
            self.log.write(line)
            self.log.flush()
            try:
                v = json.loads(line)
            except ValueError:
                v = {}
                if "panicked" in line:
                    self.counts["panic"] += 1
            if v.get("event") == "generation_published":
                self.generation = v.get("generation")
                self.counts["published_" + str(v.get("kind"))] += 1
            if v.get("event") == "listening":
                if v.get("listener") == "query":
                    self.query = v.get("addr")
                else:
                    self.ops = v.get("addr")
            lvl = str(v.get("level", "")).lower()
            if lvl in ("warn", "error"):
                self.counts[lvl] += 1
                self.counts[lvl + ":" + str(v.get("event"))] += 1
            if "panic" in line:
                self.counts["panic"] += 1

    def stop(self):
        if self.p.poll() is None:
            self.p.send_signal(signal.SIGTERM)
            try:
                self.p.wait(30)
            except subprocess.TimeoutExpired:
                self.p.kill()
                self.p.wait()
        return self.p.returncode


def call(addr, who, tool, args, timeout=120):
    req = urllib.request.Request("http://%s/v1/tools/%s" % (addr, tool), data=json.dumps(args).encode(),
                                 headers={"Authorization": "Bearer " + TOKENS[who],
                                          "Content-Type": "application/json"}, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        body = e.read()
        try:
            return e.code, json.loads(body)
        except ValueError:
            return e.code, {"raw": body.decode(errors="replace")}


# --------------------------------------------------------------- reader

def query_spec(rng):
    r = rng.random()
    if r < 0.15:
        return tok(rng.choice(REPOS)), False, True
    if r < 0.30:
        return "w%d[0-9]%d" % (rng.randrange(20), rng.randrange(10)), True, True
    if r < 0.40:
        return "%s|%s" % (rng.choice(WORDS[:200]), rng.choice(WORDS[:200])), True, True
    w = rng.choice(WORDS)
    return w, rng.random() < 0.3, rng.random() < 0.5


def truth(w, repo_id, commit, pattern, regex, cs):
    """`git grep` at `commit`: {(path, line): text}."""
    repo = repo_id.rsplit("/", 1)[-1]
    args = ["grep", "-n", "-I", "--no-color", "-E" if regex else "-F"]
    if not cs:
        args.append("-i")
    args += ["-e", pattern, commit, "--"]
    r = subprocess.run(["git", *args], cwd=w.remote(repo), env=GIT_ENV, capture_output=True)
    if r.returncode not in (0, 1):
        raise RuntimeError("git grep %s %s: %s" % (repo, commit, r.stderr.decode(errors="replace")))
    out = {}
    for line in r.stdout.decode(errors="surrogateescape").splitlines():
        _, path, n, text = line.split(":", 3)
        out[(path, int(n))] = text
    return out


def stable_truth(w, repo_id, commit, pattern, regex, cs):
    """`truth` repeated until two runs in a row are equal (at most 6 runs)."""
    prev = truth(w, repo_id, commit, pattern, regex, cs)
    for _ in range(5):
        cur = truth(w, repo_id, commit, pattern, regex, cs)
        if cur == prev:
            return cur
        prev = cur
    raise RuntimeError("git grep %s %s: no two runs in a row agreed" % (repo_id, commit))


class Reader(threading.Thread):
    def __init__(self, w, server, rng, stop, stats, lock):
        super().__init__(daemon=True)
        self.w, self.server, self.rng, self.stop, self.stats, self.lock = w, server, rng, stop, stats, lock

    def note(self, key, n=1):
        with self.lock:
            self.stats[key] += n

    def fail(self, kind, msg):
        with self.lock:
            self.stats[kind] += 1
            self.stats["anomalies"].append("%s %s: %s" % (time.strftime("%H:%M:%S"), kind, msg[:2000]))
        print("ANOMALY %s: %s" % (kind, msg[:500]), flush=True)

    def refused(self, who, tool, v):
        # The caps are set to at least --readers (setup), so no call of the
        # soak's may be refused as overloaded: one that is, is a failure.
        self.fail("overloaded", "%s %s: HTTP 429 %s" % (who, tool, json.dumps(v)))

    def run(self):
        while not self.stop.is_set():
            try:
                self.one()
            except Exception as e:
                self.fail("harness_error", repr(e))
            self.stop.wait(self.rng.uniform(0.05, 0.3))

    def one(self):
        rng, addr = self.rng, self.server.query
        who = rng.choice(["alice", "bob"])
        pattern, regex, cs = query_spec(rng)
        args = {"query": pattern, "regex": regex, "case_sensitive": cs, "k": None,
                "refs": ["refs/**"], "mode": "matches"}
        t = time.time()
        st, v = call(addr, who, "search_code", args)
        lat = time.time() - t
        with self.lock:
            self.stats["latencies"].append(lat)
        if st != 200:
            code = (v.get("error") or {}).get("code", str(st))
            self.note("http_%s_%s" % (st, code))
            if st == 429:
                self.refused(who, "search_code", v)
            return
        self.note("answers")
        snap = v.get("snapshot")
        if who == "bob":
            self.leak_scan(json.dumps(v), "search_code")
        # Every visible (repo, ref) at the answer's snapshot.
        refs = {}
        after = None
        while True:
            la = {"snapshot": snap, "limit": 500}
            if after:
                la["after"] = after
            st, lr = call(addr, who, "list_repos", la)
            if st != 200:
                self.note("unverifiable_list_repos_%s" % st)
                if st == 429:
                    self.refused(who, "list_repos", lr)
                return
            if who == "bob":
                self.leak_scan(json.dumps(lr), "list_repos")
            res = lr.get("results") or {}
            for row in res.get("repos", []):
                if row.get("state") != "indexed":
                    self.note("repo_state_" + str(row.get("state")))
                st, rr = call(addr, who, "list_refs", {"repo": row["repo"], "snapshot": snap})
                if st != 200:
                    self.note("unverifiable_list_refs_%s_%s" % (st, (rr.get("error") or {}).get("code")))
                    if st == 429:
                        self.refused(who, "list_refs", rr)
                    return
                if who == "bob":
                    self.leak_scan(json.dumps(rr), "list_refs")
                for ref in (rr.get("results") or {}).get("refs", []):
                    if ref.get("indexed") is True:
                        refs[(row["repo"], ref["name"])] = ref["commit"]
                    else:
                        self.note("ref_not_indexed")
            after = res.get("next_after") or lr.get("next_after")
            if not after:
                break
        got = {}
        for row in v.get("results", []):
            key = (row["repo"], row["ref"])
            if refs.get(key) != row["indexed_commit"]:
                self.fail("wrong_answer", "%s %s: row %s@%s commit %s, list_refs %s" % (
                    who, args, key[0], key[1], row["indexed_commit"], refs.get(key)))
            for n, text in row["lines"]:
                got[(key[0], key[1], row["path"], n)] = text
        def want_of(grep):
            want = {}
            for (repo, ref), commit in refs.items():
                for (path, n), text in grep(self.w, repo, commit, pattern, regex, cs).items():
                    want[(repo, ref, path, n)] = text
            return want

        def diff(want):
            missing = sorted(set(want) - set(got))
            extra = sorted(set(got) - set(want))
            differ = [k for k in got if k in want and got[k] != want[k][:len(got[k])]]
            return missing, extra, differ

        want = want_of(truth)
        missing, extra, differ = diff(want)
        if missing or extra or differ:
            # `git grep` at a fixed commit has been seen to drop a line (exit
            # 0) while a push lands in the same bare repo. Before judging,
            # recompute the truth until two runs in a row agree; the answer
            # plays no part in that choice.
            stable = want_of(stable_truth)
            if stable != want:
                self.note("truth_flaky")
                print("TRUTH_FLAKY %s %s: first grep %d lines, stable grep %d" % (
                    who, args, len(want), len(stable)), flush=True)
                want = stable
                missing, extra, differ = diff(want)
        complete = v.get("complete") is True
        if extra or differ:
            self.fail("wrong_answer", "%s %s snapshot %s generation %s: extra %s differ %s; %s" % (
                who, args, snap, v.get("generation"), extra[:5], differ[:5],
                self.explain((extra + differ)[:3], refs, got, pattern, regex, cs)))
        elif missing and complete:
            self.fail("false_negative", "%s %s snapshot %s generation %s complete=true: missing %s; %s" % (
                who, args, snap, v.get("generation"), missing[:5],
                self.explain(missing[:3], refs, got, pattern, regex, cs)))
        elif missing:
            if not v.get("skipped"):
                self.fail("wrong_answer", "%s %s: incomplete without skipped" % (who, args))
            self.note("incomplete_disclosed")
        else:
            self.note("checked_exact")
        self.note("checked")
        self.note("checked_lines", len(want))
        if not complete:
            self.note("complete_false")
            for sk in v.get("skipped") or []:
                why = sk.get("reason") or sk.get("code") if isinstance(sk, dict) else None
                self.note("skipped_%s" % (why or "unknown"))
            if not v.get("skipped"):
                self.note("complete_false_reason_%s" % v.get("truncation_reason"))

    def explain(self, keys, refs, got, pattern, regex, cs):
        """For each (repo, ref, path, line): the commit, the line's text at
        that commit (`git show`), what the answer said, and a second `git
        grep` (rules out a flaky truth)."""
        out = []
        for (repo, ref, path, n) in keys:
            commit = refs.get((repo, ref))
            r = subprocess.run(["git", "show", "%s:%s" % (commit, path)], cwd=self.w.remote(
                repo.rsplit("/", 1)[-1]), env=GIT_ENV, capture_output=True)
            lines = r.stdout.decode(errors="replace").split("\n")
            at = lines[n - 1] if r.returncode == 0 and 0 < n <= len(lines) else "<%s>" % r.returncode
            again = truth(self.w, repo, commit, pattern, regex, cs).get((path, n))
            out.append("%s@%s %s:%d commit %s: git show %r; answer %r; grep again %r" % (
                repo, ref, path, n, commit, at, got.get((repo, ref, path, n)), again))
        return " | ".join(out)

    def leak_scan(self, text, where):
        for repo in HIDDEN_FROM_BOB:
            for needle in (repo, tok(repo)):
                if needle in text:
                    self.fail("leak", "bob %s names %s: %s" % (where, needle, text[:800]))


# -------------------------------------------------------------- metrics

def rss_kb(pid):
    r = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True)
    return int(r.stdout.strip() or 0)


def fds(pid):
    r = subprocess.run(["lsof", "-n", "-P", "-p", str(pid)], capture_output=True)
    return max(0, len(r.stdout.splitlines()) - 1)


def dir_stats(path):
    total, entries = 0, 0
    for root, dirs, files in os.walk(path):
        entries += len(dirs) + len(files)
        for f in files:
            try:
                total += os.lstat(os.path.join(root, f)).st_size
            except OSError:
                pass
    return total, entries


def generation(ops_addr):
    try:
        with urllib.request.urlopen("http://%s/metrics" % ops_addr, timeout=5) as r:
            m = re.search(rb"^lf_index_generation (\d+)", r.read(), re.M)
            return int(m.group(1)) if m else None
    except Exception:
        return None


def pct(xs, q):
    if not xs:
        return None
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))]


# ----------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", required=True, help="lanternfish-daemon release binary")
    ap.add_argument("--work", required=True, help="scratch directory to create (must not exist)")
    ap.add_argument("--minutes", type=float, default=75)
    ap.add_argument("--readers", type=int, default=3,
                    help="reader threads (1 to 1024; the daemon's in-flight caps are set to at least this)")
    ap.add_argument("--sample-s", type=float, default=30)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--write-delay", type=float, nargs=2, default=[0.5, 2.5], metavar=("MIN", "MAX"),
                    help="seconds between writer steps (uniform)")
    ap.add_argument("--keep", action="store_true", help="keep --work afterwards")
    ap.add_argument("--compact-min-interval-s", type=int, default=300,
                    help="index.compact.min_interval_s, so compaction runs during the soak")
    ap.add_argument("--min-free-gib", type=float, default=30,
                    help="end the run early when the --work volume has less free space")
    a = ap.parse_args()
    if not 1 <= a.readers <= 1024:
        ap.error("--readers must be 1 to 1024 (the largest [serve.in_flight] cap)")
    rng = random.Random(a.seed)
    w = World(a.work)
    w.compact_min = a.compact_min_interval_s
    w.readers = a.readers
    gitd, cfgs = setup(w, os.path.abspath(a.bin), rng)
    daemon = Proc("daemon", os.path.abspath(a.bin), cfgs["daemon"], w.logs)
    server = None
    stop = threading.Event()
    stats = collections.Counter()
    stats["latencies"] = []
    stats["anomalies"] = []
    lock = threading.Lock()
    samples = []
    gaps = []
    start = time.time()
    counted = 0.0
    try:
        deadline = time.time() + 180
        while not daemon.ops and time.time() < deadline:
            time.sleep(0.2)
        # The server is started once the first generation exists.
        while time.time() < deadline and daemon.generation is None:
            time.sleep(0.5)
        server = Proc("server", os.path.abspath(a.bin), cfgs["server"], w.logs)
        deadline = time.time() + 120
        while not server.query and time.time() < deadline:
            time.sleep(0.2)
        if not server.query:
            raise SystemExit("server did not listen; see %s" % w.logs)
        print("daemon pid %d ops %s; server pid %d query %s" % (
            daemon.p.pid, daemon.ops, server.p.pid, server.query), flush=True)
        threads = [Writer(w, random.Random(a.seed * 7919), stop, stats, a.write_delay)]
        threads += [Reader(w, server, random.Random(a.seed * 104729 + i), stop, stats, lock)
                    for i in range(a.readers)]
        for t in threads:
            t.start()
        start = last = time.time()
        lat_seen = 0
        while counted < a.minutes * 60:
            try:
                time.sleep(a.sample_s)
            except KeyboardInterrupt:
                print("INTERRUPTED: ending the run early", flush=True)
                break
            now = time.time()
            dt = now - last
            last = now
            if dt > 3 * a.sample_s:
                gaps.append((time.strftime("%H:%M:%S", time.localtime(now)), round(dt)))
            else:
                counted += dt
            free = shutil.disk_usage(w.work).free / 2 ** 30
            if free < a.min_free_gib:
                print("LOW DISK: %.1f GiB free; ending the run early" % free, flush=True)
                break
            for p in (daemon, server):
                if p.p.poll() is not None:
                    raise SystemExit("%s exited with %s; see %s" % (p.name, p.p.returncode, w.logs))
            with lock:
                lats = stats["latencies"][lat_seen:]
                lat_seen = len(stats["latencies"])
                snap = {k: v for k, v in stats.items() if isinstance(v, int)}
            size, entries = dir_stats(os.path.join(w.data, "index"))
            s = {
                "t_min": round(counted / 60, 1), "wall": time.strftime("%H:%M:%S"),
                "daemon_rss_mb": round(rss_kb(daemon.p.pid) / 1024, 1),
                "server_rss_mb": round(rss_kb(server.p.pid) / 1024, 1),
                "daemon_fds": fds(daemon.p.pid), "server_fds": fds(server.p.pid),
                "index_mb": round(size / 2 ** 20, 2), "index_entries": entries,
                "free_gib": round(free, 1),
                "generation": daemon.generation,
                "served_generation": generation(server.ops),
                "compactions": daemon.counts["published_compacted"],
                "queries": len(lats),
                "p50_ms": round(1000 * (pct(lats, 0.5) or 0)), "p95_ms": round(1000 * (pct(lats, 0.95) or 0)),
                "p99_ms": round(1000 * (pct(lats, 0.99) or 0)),
                "checked": snap.get("checked", 0), "false_negative": snap.get("false_negative", 0),
                "wrong": snap.get("wrong_answer", 0), "leak": snap.get("leak", 0),
                "warn": daemon.counts["warn"] + server.counts["warn"],
                "error": daemon.counts["error"] + server.counts["error"],
                "panic": daemon.counts["panic"] + server.counts["panic"],
            }
            samples.append(s)
            print("SAMPLE " + json.dumps(s), flush=True)
    finally:
        stop.set()
        time.sleep(1)
        codes = {"daemon": daemon.stop()}
        if server:
            codes["server"] = server.stop()
        os.killpg(gitd.pid, signal.SIGTERM)
        gitd.wait()
        print("STOPPED daemon, server and git daemon: exit codes %s" % codes, flush=True)
    summary = {k: v for k, v in stats.items() if isinstance(v, int)}
    summary["gaps"] = gaps
    summary["counted_minutes"] = round(counted / 60, 1)
    summary["wall_minutes"] = round((time.time() - start) / 60, 1)
    lats = stats["latencies"]
    summary["latency_ms"] = {q: round(1000 * (pct(lats, q) or 0)) for q in (0.5, 0.95, 0.99)}
    summary["log_counts"] = {"daemon": dict(daemon.counts), "server": dict(server.counts if server else {})}
    summary["anomalies"] = stats["anomalies"][:50]
    with open(os.path.join(w.work, "summary.json"), "w") as f:
        json.dump({"summary": summary, "samples": samples}, f, indent=1)
    print("SUMMARY " + json.dumps(summary), flush=True)
    if not a.keep:
        shutil.copy(os.path.join(w.work, "summary.json"), w.work.rstrip("/") + "-summary.json")
        for name in ("daemon", "server"):
            shutil.copy(os.path.join(w.logs, name + ".log"), w.work.rstrip("/") + "-%s.log" % name)
        shutil.rmtree(w.work)
        print("DELETED %s (summary and logs kept next to it)" % w.work, flush=True)
    bad = summary.get("false_negative", 0) + summary.get("wrong_answer", 0) + summary.get("leak", 0) \
        + summary.get("overloaded", 0) + sum(c.get("panic", 0) for c in summary["log_counts"].values())
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()

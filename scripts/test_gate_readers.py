#!/usr/bin/env python3
"""The gate's scoped plan runs every test that reads what the change touches.

Most tests read their own crate, and the plan follows the crates' dependencies.
This looks in the sources for the others: tests of a crate that read files
outside it, and script tests that read documents or crates. Each is named here
with what it reads, and the plan of a change there must have it. A test that is
new, or reads more than is said here, fails until it is named, and then until the
plan runs it (READERS and SCRIPT_READERS in scripts/gate.sh).
"""
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
AREAS = ("docs", "ops", "scripts", "eval", "crates")

# Sources that find the repository's root from their crate, and what they read
# there. "full": only files whose change is a full gate by itself. "manual": only
# a test marked #[ignore].
LEAVE = {
    "crates/lanternfish-client/tests/ci_absence.rs": "docs scripts",  # and its own crate
    "crates/lanternfish-client/tests/setup_mcp.rs": "ops",
    "crates/lanternfish-core/src/fixtures.rs": "full",
    "crates/lanternfish-daemon/tests/docs_checks.rs": "docs ops scripts crates md",
    "crates/lanternfish-daemon/tests/e2e_gitlab.rs": "ops",
    "crates/lanternfish-daemon/tests/e2e_stand.rs": "ops",
    "crates/lanternfish-daemon/tests/estimate.rs": "dependency",
    "crates/lanternfish-daemon/tests/fix_coverage_recipe.rs": "docs",
    "crates/lanternfish-daemon/tests/pilot_config.rs": "ops",
    "crates/lanternfish-daemon/tests/quickstart_sidecar.rs": "ops",
    "crates/lanternfish-daemon/tests/quickstart_team.rs": "ops",
    "crates/lanternfish-daemon/tests/quickstart_ux.rs": "ops",
    "crates/lanternfish-daemon/tests/reference_config.rs": "docs ops",
    "crates/lanternfish-daemon/tests/release_files.rs": "ops scripts docs",
    "crates/lanternfish-daemon/tests/sb_import.rs": "docs",
    "crates/lanternfish-index/tests/nav_measure.rs": "manual",
    "crates/lanternfish-index/tests/test_seams.rs": "ops manifests",
    "crates/lanternfish-server/tests/deps_union.rs": "eval",
    "crates/lanternfish-server/tests/identity.rs": "full",
}
# Script tests that name documents or crates, themselves or through a script that
# they run, and what they read of them. "": only names, or files of their own.
SCRIPTS = {
    "ops/install/clean-machine-test.sh": "",
    "ops/install/install-test.sh": "",
    "ops/quickstart/quickstart-test.sh": "docs",  # its messages name the guide only where it is
    "ops/quickstart/smoke-guard-test.sh": "",
    "ops/quickstart/smoke-refusal-test.sh": "",
    "scripts/cloud-setup-test.sh": "",
    "scripts/gate-builds-test.sh": "",
    "scripts/gate-linux-test.sh": "",
    "scripts/gate-outcomes-test.sh": "",
    "scripts/gate-scripts-test.sh": "crates",
    "scripts/gate-test.sh": "crates",
    "scripts/macos-results-test.sh": "",
    "scripts/macos-tests-test.sh": "crates",
    "scripts/release-finish-test.sh": "docs",
    "scripts/release-manifest-test.sh": "docs",
    "scripts/release-test.sh": "docs",
    "scripts/test_gate_readers.py": "crates",
    "scripts/test_maintenance.py": "",
    "scripts/test_release_workflow.py": "",
}


TEST_FILE = re.compile(r"test_.*\.py|test-.*\.sh|.*-test\.sh")


def git(*args, cwd=ROOT):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout


def tracked(*where):
    return [f for f in git("ls-files", "-z", "--", *where).split("\0") if f and (ROOT / f).is_file()]


def read(path):
    return (ROOT / path).read_text(encoding="utf-8", errors="replace")


def leaves_crate(text):
    """Does this source go up from its crate's directory?"""
    for m in re.finditer(r'(?:CARGO_MANIFEST_DIR|CARGO_WORKSPACE_DIR)"', text):
        near = text[m.end():m.end() + 240].split(";")[0]
        if re.search(r"\.\./|/\.\.|ancestors\(|parent\(|\bpop\(", near):
            return True
    # Without the crate's directory: a test starts in it.
    return bool(re.search(r'(?:read_to_string|read_dir|File::open|fs::read|read)\(\s*"\.\./', text))


def literals(text):
    """The parts of the repository that string literals name."""
    found = set(re.findall(r'"(?:/\.\./\.\./|(?:\.\./)+)?(%s)(?=[/"])' % "|".join(AREAS), text))
    if re.search(r'(?:\bread|root\(\)\.join)\(\s*"[A-Z][A-Z-]+\.md"', text):
        found.add("md")
    return found


def included(path, text):
    """Files outside the crate that the compiler reads into this source."""
    crate = "/".join(path.split("/")[:2]) + "/"
    for m in re.finditer(r'(?:include(?:_str|_bytes)?!\s*\(\s*|#\[(?:cfg_attr\([^"\]]*)?path\s*=\s*)"([^"]+)"', text):
        to = os.path.normpath(os.path.join(os.path.dirname(path), m[1]))
        if not to.startswith(crate):
            yield to


class Plan:
    """The gate's own plan of a change, in a copy of this tree."""

    def __init__(self, where):
        self.tree = Path(where, "tree")
        self.tree.mkdir()
        for f in tracked():
            to = self.tree / f
            to.parent.mkdir(parents=True, exist_ok=True)
            to.write_bytes((ROOT / f).read_bytes())
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "LF_GATE_", "CARGO_BUILD"))}
        self.env.update(LF_GATE_DIR=str(Path(where, "gate")), GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
                        GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
        self.git("init", "-q", "-b", "main")
        self.git("add", "-A", "-f")
        self.git("commit", "-q", "-m", "base")
        Path(where, "gate").mkdir()
        now = subprocess.run(["date", "+%s"], check=True, capture_output=True, text=True).stdout.strip()
        Path(where, "gate", "last-full").write_text(
            "%s a full pass\nrepository=%s\n" % (now, os.path.realpath(self.tree / ".git")))

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.tree, check=True, env=self.env, stdout=subprocess.DEVNULL)

    def of(self, path):
        """(the tier, the crates tested, the script test files) of a change to this file"""
        self.git("checkout", "-q", "-B", "change", "main")
        to = self.tree / path
        to.parent.mkdir(parents=True, exist_ok=True)
        with open(to, "ab") as f:
            f.write(b"\n")
        self.git("add", "-A", "-f")
        self.git("commit", "-q", "-m", "change")
        out = subprocess.run(["bash", str(self.tree / "scripts/gate.sh"), "--plan"], cwd=self.tree, env=self.env,
                             check=True, capture_output=True, text=True).stdout
        line = {k: v for k, _, v in (l.strip().partition(": ") for l in out.splitlines())}
        return line["gate"], line["tests"], line["test files"].split()

    def recheck(self):
        """the same of a commit that passed, once main has a new document"""
        self.git("checkout", "-q", "-B", "passed", "main")
        (self.tree / "crates/lanternfish-server/src/new.rs").write_text("\n")
        self.git("add", "-A", "-f")
        self.git("commit", "-q", "-m", "passed")
        passed = git("rev-parse", "HEAD", cwd=self.tree).strip()
        gate = Path(self.env["LF_GATE_DIR"])
        for d in ("results", "proof"):
            (gate / d).mkdir(exist_ok=True)
        (gate / "results" / passed).write_text("GATE PASS x [full: --full was given]\n")
        files = " ".join(f for f in tracked("eval", "ops", "scripts") if TEST_FILE.fullmatch(os.path.basename(f)))
        (gate / "proof" / passed).write_text(
            "tree=%s\ngate=%s\nbase=main\nbase_tip=x\nlint=1\ntests=--workspace\nscripts=%s\nslow=\nallowed=\nend=1\n"
            % (passed, git("rev-parse", "HEAD:scripts/gate.sh", cwd=self.tree).strip(), files))
        self.git("branch", "-f", "before", "main")
        self.git("checkout", "-q", "main")
        (self.tree / "docs/new.md").write_text("new\n")
        self.git("add", "-A", "-f")
        self.git("commit", "-q", "-m", "a document")
        self.git("checkout", "-q", "passed")
        self.git("merge", "-q", "--no-edit", "main")
        out = subprocess.run(["bash", str(self.tree / "scripts/gate.sh"), "--plan"], cwd=self.tree, env=self.env,
                             check=True, capture_output=True, text=True).stdout
        self.git("branch", "-f", "main", "before")
        line = {k: v for k, _, v in (l.strip().partition(": ") for l in out.splitlines())}
        return line["gate"], line["tests"], line["test files"].split()


class Readers(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.tmp.cleanup)
        cls.gate = Plan(cls.tmp.name)
        cls.crates = sorted({f.split("/")[1] for f in tracked("crates") if f.count("/") > 1})
        cls.plans = {}

    def plan(self, path):
        if path not in self.plans:
            self.plans[path] = self.gate.of(path)
            if path.split("/")[0] in AREAS and path.count("/") > 1:
                # Were it a full one, it would show nothing.
                self.assertRegex(self.plans[path][0], r"^scoped: ", path)
        return self.plans[path]

    def runs(self, path, crate, why):
        tier, tests, _ = self.plan(path)
        self.assertTrue(tests == "--workspace" or "-p " + crate in re.findall(r"-p \S+", tests),
                        "%s, and the plan of a change to %s leaves its tests out (READERS in scripts/gate.sh): %s, %s"
                        % (why, path, tier, tests))

    def test_what_is_named_here_exists(self):
        for f in list(LEAVE) + list(SCRIPTS):
            self.assertTrue((ROOT / f).is_file(), "%s is named in this test and does not exist" % f)

    def test_crates_that_read_outside_themselves(self):
        seen = set()
        for f in tracked("crates"):
            if not f.endswith(".rs"):
                continue
            text, crate = read(f), f.split("/")[1]
            for to in included(f, text):
                self.runs(to, crate, "%s includes %s" % (f, to))
            if not leaves_crate(text):
                continue
            seen.add(f)
            self.assertTrue(f in LEAVE, "%s reads files outside its crate: say which, in LEAVE in scripts/test_gate_readers.py" % f)
            said = set(LEAVE[f].split())
            if "manual" in said:
                tests, ignored = (len(re.findall(p, text, re.M)) for p in (r"^\s*#\[test\]", r"^\s*#\[ignore"))
                self.assertEqual(tests, ignored, "%s has a test that is not ignored" % f)
                continue
            # (Its own crate and one it depends on do not count.)
            own = {"crates"} if not re.search(r'"crates"|"/?(?:\.\./)*crates/(?!%s[/"])' % re.escape(crate), text) else set()
            unsaid = literals(text) - said - own - ({"crates"} if "manifests" in said else set())
            self.assertFalse(unsaid, "%s also names %s: say so in LEAVE in scripts/test_gate_readers.py"
                             % (f, ", ".join(sorted(unsaid))))
            for area in said & set(AREAS) - {"crates"}:
                self.runs(area + "/some/new-file", crate, "%s reads %s/" % (f, area))
            if "md" in said:
                self.runs("README.md", crate, "%s reads the documents at the top" % f)
            for c in self.crates if said & {"crates", "manifests"} else ():
                self.runs("crates/%s/%s" % (c, "src/new.rs" if "crates" in said else "Cargo.toml"), crate,
                          "%s reads every crate" % f)
        self.assertEqual(seen, set(LEAVE), "LEAVE in this test names a file that stays in its crate")

    def test_script_tests(self):
        tests = [f for f in tracked("eval", "ops", "scripts")
                 if TEST_FILE.fullmatch(os.path.basename(f))]
        # What each script says, without its comments.
        text = {f: "\n".join(l for l in read(f).splitlines() if not l.lstrip().startswith("#"))
                for f in tracked("eval", "ops", "scripts") if not f.endswith((".md", ".allow"))}
        calls = {f: {g for g in text if g != f and g not in tests and "." in os.path.basename(g)
                     and re.search(r"(?<![\w.-])%s(?![\w.-])" % re.escape(os.path.basename(g)), text[f])} for f in text}
        unnamed = []
        for f in tests:
            reach, todo = set(), [f]
            while todo:
                g = todo.pop()
                if g not in reach:
                    reach.add(g)
                    todo += calls[g]
            named = {a for g in reach for a in ("docs", "crates") if re.search(r"\b%s/|/%s\b" % (a, a), text[g])}
            if named and f not in SCRIPTS:
                unnamed.append("%s (%s/)" % (f, "/, ".join(sorted(named))))
            for area in SCRIPTS.get(f, "").split():
                for path in ["docs/some/new-file"] if area == "docs" else ["crates/%s/src/new.rs" % c for c in self.crates]:
                    self.assertIn(f, self.plan(path)[2], "%s reads %s/, and the plan of a change to %s leaves it out "
                                  "(SCRIPT_READERS in scripts/gate.sh)" % (f, area, path))
            # They use each other's scripts, so a change to one runs all.
            for area in ("eval", "ops", "scripts"):
                self.assertIn(f, self.plan(area + "/some/new-file")[2], "a change to %s/" % area)

        self.assertFalse(unnamed, "these, or scripts that they run, name documents or crates: say in SCRIPTS in "
                         "scripts/test_gate_readers.py what they read there")

    def test_a_docs_recheck_runs_what_reads_documents(self):
        _, tests, files = self.plan("docs/some/new-file")
        tier, again, files_again = self.gate.recheck()
        self.assertRegex(tier, "^docs re-check of ")
        self.assertEqual((tests.split(), files), (again.split(), files_again))

    def test_the_rest_is_a_full_gate(self):
        for path in ("Cargo.toml", "rust-toolchain.toml", "fixtures/golden.json", "corpus/tiers/new.toml",
                     ".github/workflows/ci.yml", ".config/nextest.toml", "LICENSE", "NOTICE", "crates/new-file", "new/file"):
            self.assertRegex(self.plan(path)[0], r"^full: ", path)


if __name__ == "__main__":
    unittest.main()

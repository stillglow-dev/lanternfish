#!/usr/bin/env python3
"""The gate's scoped plan runs every test that reads what the change touches.

Most tests read their own crate, and the plan follows the crates' dependencies.
This looks in the sources, as far as words show it, for the others: tests of a crate that read files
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
    "crates/lanternfish-client/tests/agent_plugin_start.rs": "docs",  # docs/agents/.claude-plugin/plugin.json, docs/agents/gemini-extension.json, docs/agents/README.md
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
    "scripts/check-agent-plugin-test.sh": "docs",  # the version in docs/maintainers.md, and the --sparse line of docs/agents/README.md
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


UP = r'\.\./|/\.\.|"\.\."|\bancestors\(|\bparent\(|\bpop\('  # goes up from a directory
# What the compiler reads is found by included().
UNREAD = re.compile(r'include(?:_str|_bytes)?!\s*\(\s*"[^"]*"')
HERE = r'CARGO_(?:MANIFEST|WORKSPACE)_DIR"|\bcurrent_dir\(\)'  # the crate's; a test starts in it


def leaves_crate(text):
    """Does this source go up from its crate's directory, or ask for the repository's?

    It reads words, not Rust: see "What it does not see" in docs/maintainers.md.
    """
    def goes_up(name, near):
        return any(re.search(UP, text[m.end():m.end() + near].split(";")[0]) for m in re.finditer(name, text))

    if goes_up(HERE, 240) or "--show-toplevel" in text:
        return True
    # Through a name that the directory was given: a variable, a constant, a function.
    named = re.findall(r"\b(?:let(?: mut)?|const|static) (\w{2,})\b[^;=]*=[^;]*?(?:%s)" % HERE, text)
    named += re.findall(r"\bfn (\w{2,})\([^)]*\)[^{;]*\{[^;}]*?(?:%s)" % HERE, text)
    if any(goes_up(r"\b%s\b" % n, 40) for n in named):
        return True
    # Without the directory, as a test starts in it: a path to a part of the
    # repository or to a document at its top, a path up that is opened or given to a
    # program, or two directories up and no more.
    return bool(re.search(r'"(?:\.\./)+(?:(?:%s)[/"]|[A-Z][A-Z-]+\.md")' % "|".join(AREAS), UNREAD.sub("", text))
                or re.search(r'\b(?:current_dir|read_to_string|read_dir|open|read|args?)\(\s*&?\[?"\.\.[/"]', text)
                or re.search(r'\b(?:new|from|join|push)\(\s*"\.\./\.\./?"|"\.\."\)\s*\.join\(\s*"\.\."', text))


def literals(text):
    """The parts of the repository that string literals name."""
    found = set(re.findall(r'(?:"|\.\./)(%s)(?=[/"])' % "|".join(AREAS), text))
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


def names_script(text, script):
    """Does this script name that one? One without a suffix, with its directory."""
    name = os.path.basename(script)
    if "." not in name:
        name = "/".join(script.split("/")[-2:])
    return bool(re.search(r"(?<![\w.-])%s(?![\w.-])" % re.escape(name), text))


def names_area(text, area):
    """Does this script name a file there, or the directory: in a path, alone in quotes, or for cd?"""
    return bool(re.search(r"""\b%s/|/%s\b|["']%s["']|\bcd %s\b""" % ((area,) * 4), text))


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

    def test_the_ways_a_script_names_a_file(self):
        for text in ("cat docs/x", 'cat "$ROOT/docs"', "(ROOT / 'docs').iterdir()", "cd docs && ls"):
            self.assertTrue(names_area(text, "docs"), text)
        self.assertFalse(names_area("the docs say", "docs"))
        self.assertTrue(names_script('. "$HERE/lib.sh"', "ops/x/lib.sh"))
        self.assertTrue(names_script('. "$ROOT/ops/x/lib"', "ops/x/lib"))
        self.assertFalse(names_script("a lib of its own", "ops/x/lib"))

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

    def test_the_ways_out_of_a_crate(self):
        ways = {
            "one path": 'read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/x.md"))',
            "join": 'fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("docs/x.md"))',
            "a neighbour": 'Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("lanternfish-core")',
            "a variable": 'let dir = env!("CARGO_MANIFEST_DIR"); let x = 1; read(format!("{dir}/../../docs/x.md"))',
            "a variable's parent": 'let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")); let up = dir.parent();',
            "a constant": 'const DIR: &str = env!("CARGO_MANIFEST_DIR"); fn t() { Path::new(DIR).ancestors().nth(2); }',
            "a function": 'fn here() -> PathBuf { env!("CARGO_MANIFEST_DIR").into() } use a::b; fn t() { here().join("../x"); }',
            "two joins of any path": 'let p = start(); p.join("..").join("..")',
            "a join of both": 'start().join("../..")',
            "a program's argument": 'Command::new("cat").arg("../../docs/x.md")',
            "one of many": 'Command::new("ls").args(["../.."])',
            "a path that is only named": 'let p = "../../ops/x"; open(p)',
            "a document at the top": 'let p = "../../README.md"; open(p)',
            "a program's directory": 'Command::new("ls").current_dir("..")',
            "the current directory": 'std::env::current_dir().unwrap().parent()',
            "the current directory, named": 'let cwd = current_dir().unwrap(); let up = cwd.join("../../docs");',
            "git": 'Command::new("git").args(["rev-parse", "--show-toplevel"])',
        }
        for way, text in ways.items():
            self.assertTrue(leaves_crate(text), way)
        for text in ('Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/x")', 'let p = "../lib/index.js"; link(p)',
                     'include_str!("../../../docs/x.md")',  # see included()
                     'let dir = env!("CARGO_MANIFEST_DIR"); read(dir); let up = tmp.parent();'):
            self.assertFalse(leaves_crate(text), text)
        self.assertEqual(literals('format!("{dir}/../../docs/x") + "ops/y" + "/../../eval/z"'), {"docs", "ops", "eval"})

    def test_script_tests(self):
        tests = [f for f in tracked("eval", "ops", "scripts")
                 if TEST_FILE.fullmatch(os.path.basename(f))]
        # What each script says, without its comments.
        text = {f: "\n".join(l for l in read(f).splitlines() if not l.lstrip().startswith("#"))
                for f in tracked("eval", "ops", "scripts") if not f.endswith((".md", ".allow"))}
        calls = {f: {g for g in text if g != f and g not in tests and names_script(text[f], g)} for f in text}
        unnamed = []
        for f in tests:
            reach, todo = set(), [f]
            while todo:
                g = todo.pop()
                if g not in reach:
                    reach.add(g)
                    todo += calls[g]
            named = {a for g in reach for a in ("docs", "crates") if names_area(text[g], a)}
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

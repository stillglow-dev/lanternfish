"""Static checks of the GitHub workflows, runnable under python3 -I without
dependencies (no YAML parser: the checks read the text).

Every workflow: actions pinned by a full commit SHA with the version in a
comment, read-only permissions, no secrets, every checkout without
persisted credentials, every job with a time limit.

The release workflow (release-amd64.yml, the name main registered, so a
branch can dispatch its own copy): manual dispatch only; builds both Linux
targets on native runners and the macOS client; assembles and verifies the
complete release (release-manifest.sh --complete); makes no image archive
and collects no image sources (a release carries no Docker image: install.sh
--try builds it from the server archive, R169); runs the clean-machine
install tests; publishes nothing.
"""

import io
import json
import pathlib
import re
import sys
import unittest
import unittest.mock
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WF = ROOT / ".github" / "workflows"
RELEASE = WF / "release-amd64.yml"
# GitHub-hosted runner labels checked in GitHub's runner reference
# (2026-12): x64 and arm64 Ubuntu 24.04, Apple silicon macOS 15.
RUNNERS = {"ubuntu-latest", "ubuntu-24.04", "ubuntu-24.04-arm", "macos-15"}


def workflows():
    return sorted(WF.glob("*.yml"))


def jobs(text):
    """{job id: its text} for the top-level jobs: block."""
    m = re.search(r"^jobs:\n", text, re.M)
    assert m, "no jobs:"
    body = text[m.end():]
    out = {}
    parts = re.split(r"^  ([A-Za-z0-9_-]+):\n", body, flags=re.M)
    for i in range(1, len(parts), 2):
        out[parts[i]] = parts[i + 1]
    return out


class EveryWorkflow(unittest.TestCase):
    def test_actions_pinned_by_sha(self):
        for p in workflows():
            for line in p.read_text().splitlines():
                m = re.search(r"\buses:\s*(\S+)(.*)$", line)
                if not m:
                    continue
                self.assertRegex(m.group(1), r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$", f"{p.name}: {line.strip()}")
                self.assertRegex(m.group(2), r"^\s+# v[0-9]", f"{p.name}: no version comment: {line.strip()}")

    def test_read_only_no_secrets(self):
        for p in workflows():
            t = p.read_text()
            self.assertRegex(t, r"(?m)^permissions:\n  contents: read\n", p.name)
            self.assertNotRegex(t, r":\s*write\b", f"{p.name}: a write permission")
            self.assertNotIn("secrets.", t, f"{p.name}: uses a secret")
            self.assertNotIn("pull_request_target", t, p.name)

    def test_checkout_without_credentials(self):
        for p in workflows():
            t = p.read_text()
            n = len(re.findall(r"uses:\s*actions/checkout@", t))
            self.assertEqual(n, len(re.findall(r"(?m)^\s+persist-credentials:\s*false\s*$", t)), p.name)

    def test_every_job_has_a_time_limit_and_a_known_runner(self):
        for p in workflows():
            for name, body in jobs(p.read_text()).items():
                self.assertRegex(body, r"(?m)^    timeout-minutes: [0-9]+$", f"{p.name}: job {name}")
                m = re.search(r"(?m)^    runs-on: (.+)$", body)
                self.assertTrue(m, f"{p.name}: job {name}: no runs-on")
                label = m.group(1).strip()
                if label.startswith("${{"):
                    for lab in re.findall(r"(?m)^\s+(?:runner|- runner): (\S+)$", body):
                        self.assertIn(lab, RUNNERS, f"{p.name}: job {name}")
                else:
                    self.assertIn(label, RUNNERS, f"{p.name}: job {name}")


    def test_no_step_pipes_into_a_grep_that_ends_at_its_first_match(self):
        # The steps run under bash with pipefail: `grep -q` ends at its first
        # match, and a writer that has more to say then fails the step by the
        # pipe. The form here is `| grep ... >/dev/null`.
        quiet = re.compile(r"(?<!\|)\|\s*[ef]?grep\b[^|;&\n]*?\s(-[A-Za-z]*q[A-Za-z]*|--quiet|--silent)(?=[\s;|&)]|$)", re.M)
        for bad in ("a | grep -q x", "a |grep -Eq x", "a | grep -e x -qF", "a | grep --quiet x", "a 2>&1 | egrep -q x\n"):
            self.assertRegex(bad, quiet)
        for good in ("a | grep x >/dev/null", "a || grep -q x f", "grep -q x f", "a | grep x-q", "a | grep x | b -q"):
            self.assertNotRegex(good, quiet)
        for p in workflows():
            code = "\n".join(l for l in p.read_text().splitlines() if not l.lstrip().startswith("#"))
            self.assertEqual([m.group(0) for m in quiet.finditer(code)], [], p.name)


class GateWorkflow(unittest.TestCase):
    def test_fetches_every_platforms_crates_before_the_gate(self):
        # The gate's licence check reads the whole dependency graph with
        # `cargo metadata --offline`, which needs the crates of every
        # platform; a build fetches only those of its own.
        code = "\n".join(l for l in (WF / "ci.yml").read_text().splitlines()
                         if not l.lstrip().startswith("#"))
        gate = re.search(r"(?m)^\s+scripts/gate\.sh --full$", code)
        self.assertTrue(gate, "ci.yml: no full gate")
        steps = re.split(r"(?m)^      - ", code[:gate.start()])[1:]
        fetch = [i for i, s in enumerate(steps) if re.search(r"(?m)^\s+run: cargo fetch --locked$", s)]
        self.assertEqual(len(fetch), 1, "ci.yml: one `cargo fetch --locked` (no --target) before the gate")
        self.assertNotRegex(steps[fetch[0]], r"(?m)^\s+(if|continue-on-error):")
        cache = [i for i, s in enumerate(steps) if "Swatinem/rust-cache@" in s]
        self.assertTrue(cache and cache[0] < fetch[0], "ci.yml: the cache is restored before the fetch")


class ReleaseWorkflow(unittest.TestCase):
    def setUp(self):
        self.t = RELEASE.read_text()
        self.jobs = jobs(self.t)

    def test_manual_only(self):
        on = re.search(r"(?ms)^on:\n(.*?)^\S", self.t).group(1)
        self.assertIn("workflow_dispatch:", on)
        for trig in ("push", "pull_request", "schedule", "release", "workflow_run"):
            self.assertNotRegex(on, rf"(?m)^  {trig}:", trig)

    def test_publishes_nothing(self):
        code = "\n".join(l for l in self.t.splitlines() if not l.lstrip().startswith("#"))
        for bad in ("gh release", "gh api", "docker push", "docker login", "git push", "git tag",
                    "release-sign.sh", "release-finish.sh", "id-token", "attestations"):
            self.assertNotIn(bad, code, bad)

    def test_builds_every_asset(self):
        self.assertRegex(self.t, r"runner: ubuntu-24\.04\n\s+arch: amd64")
        self.assertRegex(self.t, r"runner: ubuntu-24\.04-arm\n\s+arch: arm64")
        self.assertIn("--platform \"linux/${ARCH}\"", self.t)
        self.assertNotIn("--image-archive", self.code())
        self.assertIn("--image --tag", self.t)
        self.assertIn("--platform darwin/arm64", self.t)
        self.assertRegex(self.jobs.get("macos", ""), r"runs-on: macos-15")

    def test_assembles_the_complete_release(self):
        a = self.jobs.get("assemble", "")
        self.assertIn("release-manifest.sh assemble --complete", a)
        self.assertIn("release-manifest.sh verify --complete", a)
        self.assertRegex(a, r"needs: \[linux, macos\]")

    def code(self):
        return "\n".join(l for l in self.t.splitlines() if not l.lstrip().startswith("#"))

    def test_no_image_archive_and_no_image_sources(self):
        # R169: no Debian or git binary is distributed, so no image archive
        # is built, kept or verified, and no GPL source archive is made.
        code = self.code()
        for bad in ("--image-archive", "IMAGE-SHA256SUMS", "release-image-sources.sh", "image-sources",
                    "lanternfish-daemon-${VERSION}"):
            self.assertNotIn(bad, code, bad)

    def test_checks_the_base_image_index(self):
        # R169: install.sh --try builds on the pinned base for the engine's
        # architecture; the image facts cannot tell (the platform is what
        # --platform asked for), so the release checks the digest itself.
        a = self.jobs.get("assemble", "")
        self.assertIn("docker buildx imagetools inspect --raw", a)
        self.assertIn("ops/release/check-base-index.py", a)
        self.assertIn("ops/release/runtime.digest", a)
        self.assertLess(a.index("check-base-index.py"), a.index("release-manifest.sh assemble --complete"))

    def test_the_base_index_check_can_fail_the_job(self):
        # Its two commands run under bash -eo pipefail (the workflow's
        # default shell: `| tee` does not hide a failure), with nothing that
        # swallows their status, in a step that may not fail quietly.
        self.assertRegex(self.t, r"(?m)^defaults:\n  run:\n(    #.*\n)*    shell: bash\n")
        a = self.jobs.get("assemble", "")
        m = re.search(r"(?ms)^      - name: base image index.*?(?=^      - )", a)
        self.assertTrue(m, "no base image index step")
        step = m.group(0)
        self.assertNotIn("shell:", step)
        self.assertNotIn("continue-on-error", step)
        for line in step.splitlines():
            if "imagetools inspect --raw" in line or "check-base-index.py" in line:
                self.assertNotRegex(line, r"\|\|", line)
                self.assertNotRegex(line, r"(^|[;&])\s*(true|:)\s*$", line)
        self.assertNotIn("set +e", step)
        self.assertNotIn("set +o pipefail", step)

    def test_runs_the_clean_machine_tests(self):
        c = self.jobs.get("install-test", "")
        self.assertIn("ops/install/clean-machine.sh", c)
        self.assertRegex(c, r"(?m)^    needs: assemble-linux$")
        m = self.jobs.get("install-test-macos", "")
        self.assertIn("ops/install/clean-machine.sh", m)
        self.assertRegex(m, r"(?m)^    needs: assemble$")

    def needs(self, job, seen=None):
        """Every job a job waits for, directly or not."""
        seen = set() if seen is None else seen
        m = re.search(r"(?m)^    needs: (.+)$", self.jobs[job])
        if m:
            for n in re.findall(r"[a-z][a-z0-9-]*", m.group(1)):
                if n not in seen:
                    seen.add(n)
                    self.needs(n, seen)
        return seen

    def test_the_linux_install_tests_do_not_wait_for_macos(self):
        # GitHub can have no macOS runner for hours: what needs only Linux
        # must not wait for the macOS build.
        self.assertEqual(self.needs("install-test"), {"assemble-linux", "linux"})
        self.assertEqual(self.needs("assemble-linux"), {"linux"})
        c = self.jobs["install-test"]
        self.assertNotIn("macos", c)
        self.assertEqual(sorted(set(re.findall(r"(?m)^\s+- runner: (\S+)$", c))), ["ubuntu-24.04", "ubuntu-24.04-arm"])
        m = self.jobs["install-test-macos"]
        self.assertRegex(m, r"(?m)^    runs-on: macos-15$")
        self.assertIn("needs.assemble.outputs.artifact", m)
        self.assertEqual(self.needs("install-test-macos"), {"assemble", "linux", "macos"})

    def test_the_partial_assembly_is_marked_partial_everywhere(self):
        a = self.jobs.get("assemble-linux", "")
        self.assertRegex(a, r"(?m)^    needs: linux$")
        self.assertIn("release-manifest.sh assemble --partial --out \"$A/release-partial\"", a)
        self.assertIn("release-manifest.sh verify --partial \"$A/release-partial\"", a)
        # never complete, and never in a directory called release
        code = "\n".join(l for l in a.splitlines() if not l.lstrip().startswith("#"))
        self.assertNotIn("--complete", code)
        self.assertNotRegex(code, r"\$A/release[\"/ ]")
        self.assertRegex(a, r"artifact=lanternfish-\$\{VERSION\}-PARTIAL-linux-only-\$\{SHA\}")
        self.assertIn("PARTIAL", a.split("- name: summary")[1])
        self.assertIn("not a release", a)
        # the Linux install tests use that artifact and that directory
        c = self.jobs["install-test"]
        self.assertIn("needs.assemble-linux.outputs.artifact", c)
        self.assertIn("rel/release-partial", c)
        self.assertNotIn("needs.assemble.outputs", c)

    def test_the_complete_assembly_stays_complete_and_unmarked(self):
        a = self.jobs["assemble"]
        self.assertNotIn("PARTIAL", a)
        self.assertNotIn("--partial", a)
        self.assertRegex(a, r"artifact=lanternfish-\$\{VERSION\}-unsigned-\$\{SHA\}")
        self.assertRegex(a, r"(?m)^    needs: \[linux, macos\]$")

    def test_the_homebrew_jobs_need_the_complete_release(self):
        # The tap's generator refuses a MANIFEST without the macOS client.
        self.assertRegex(self.jobs["homebrew-test"], r"(?m)^    needs: assemble$")


HB_SCRIPT = ROOT / "ops" / "release" / "homebrew-check.sh"
HB_RUNNERS = ("ubuntu-24.04", "ubuntu-24.04-arm", "macos-15")


def step_texts(job):
    """Each step of a job's text, from its `- ` line to the next."""
    return re.split(r"(?m)^(?=      - )", job)[1:]


class HomebrewJobs(unittest.TestCase):
    """R161: the Homebrew formula is installed from this run's artifact on
    x86-64 and arm64 Linux and on Apple silicon macOS (job homebrew-test),
    or the published formula is (job homebrew-published, input
    published_formula): both through ops/release/homebrew-check.sh."""

    def setUp(self):
        self.t = RELEASE.read_text()
        self.jobs = jobs(self.t)
        self.local = self.jobs.get("homebrew-test", "")
        self.pub = self.jobs.get("homebrew-published", "")

    def test_the_input_is_optional_and_off(self):
        self.assertRegex(self.t, r"(?m)^      published_formula:\n(        .*\n)*?        type: boolean\n        default: false\n")

    def test_the_jobs_run_on_the_three_runners(self):
        for name, job in (("homebrew-test", self.local), ("homebrew-published", self.pub)):
            self.assertTrue(job, name)
            self.assertIn("runs-on: ${{ matrix.runner }}", job, name)
            self.assertEqual(sorted(re.findall(r"(?m)^\s+- runner: (\S+)$", job)), sorted(HB_RUNNERS), name)

    def test_the_local_job_follows_assemble_and_the_published_one_stands_alone(self):
        self.assertRegex(self.local, r"(?m)^    needs: assemble$")
        self.assertRegex(self.local, r"(?m)^    if: \$\{\{ !inputs\.published_formula \}\}$")
        self.assertNotRegex(self.pub, r"(?m)^    needs:")
        self.assertRegex(self.pub, r"(?m)^    if: \$\{\{ inputs\.published_formula \}\}$")
        # A check of the live tap builds nothing.
        for j in ("linux", "macos", "assemble"):
            self.assertRegex(self.jobs[j], r"(?m)^    if: \$\{\{ !inputs\.published_formula \}\}$", j)

    def test_the_generator_is_pinned_by_commit(self):
        m = re.search(r"(?m)^  TAP_COMMIT: ([0-9a-f]{40})$", self.t)
        self.assertTrue(m, "no top-level env TAP_COMMIT of 40 hex")
        steps = [s for s in step_texts(self.local)
                 if "uses: actions/checkout@" in s and re.search(r"(?m)^\s+repository: stillglow-dev/homebrew-tap$", s)]
        self.assertEqual(len(steps), 1)
        self.assertRegex(steps[0], r"(?m)^\s+ref: \$\{\{ env\.TAP_COMMIT \}\}$")
        self.assertRegex(steps[0], r"(?m)^\s+persist-credentials: false$")
        self.assertIn("--tap-commit", self.local)
        self.assertNotIn("homebrew-tap", self.pub.replace("stillglow-dev/tap/lfrg", ""))

    def test_the_local_job_uses_this_runs_artifact(self):
        self.assertRegex(self.local, r"name: \$\{\{ needs\.assemble\.outputs\.artifact \}\}")
        self.assertIn("homebrew-check.sh local", self.local)
        self.assertIn("homebrew-check.sh published", self.pub)

    def test_nothing_in_the_jobs_can_hide_a_failure(self):
        # The default shell is bash -eo pipefail, so `| tee` keeps the
        # script's status; nothing here swallows it before or after.
        self.assertRegex(self.t, r"(?m)^defaults:\n  run:\n(    #.*\n)*    shell: bash\n")
        for name, job in (("homebrew-test", self.local), ("homebrew-published", self.pub)):
            self.assertNotIn("continue-on-error", job, name)
            self.assertNotIn("shell:", job, name)
            for bad in ("set +e", "set +o pipefail", "|| true", "|| :", "; true", "&& true"):
                self.assertNotIn(bad, job, f"{name}: {bad}")
            runs = [l for l in job.splitlines() if "homebrew-check.sh" in l]
            self.assertTrue(runs, name)
            for l in runs:
                self.assertRegex(l.strip(), r"^ops/release/homebrew-check\.sh (local|published) .*2>&1 \| tee \"\$RUNNER_TEMP/[a-z./-]+\"$", l)

    def test_nothing_is_published_and_nothing_is_signed(self):
        for job in (self.local, self.pub):
            for bad in ("gh ", "git push", "docker", "brew tap-new", "release-sign", "secrets"):
                self.assertNotIn(bad, job, bad)


class HomebrewScript(unittest.TestCase):
    """ops/release/homebrew-check.sh against a fake brew (LF_BREW) that
    keeps its prefix in a temporary directory and can fail or leave things
    behind on request. It never calls a `brew` found on PATH."""

    V = "0.0.0"
    TARGETS = ("aarch64-apple-darwin", "aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl")

    FAKE_BREW = r"""#!/bin/bash
set -u
P="$FAKE/prefix"; V="$FAKE_V"
echo "brew $* (HOME=$HOME)" >> "$FAKE/calls"
fail() { [[ "${FAKE_FAIL:-}" == "$1" ]] && { echo "fake brew: $1 fails" >&2; exit 1; }; return 0; }
hang() { # STAGE: stop here (the sub-command named STAGE) until killed
  [[ "${FAKE_HANG:-}" == "$1" ]] || return 0
  if [[ "${FAKE_STUBBORN:-}" == 1 ]]; then
    ( trap '' TERM; sleep 300 ) & echo $! >> "$FAKE/hung"   # holds stdout, ignores TERM
    if [[ "${FAKE_LEADER_DIES:-}" == 1 ]]; then trap 'exit 0' TERM; echo started > "$FAKE/hanging"; wait; exit 0; fi
  else
    sleep 300 & echo $! >> "$FAKE/hung"
    if [[ "${FAKE_TIDY:-}" == 1 ]]; then trap 'sleep 0.5; echo tidied > "$FAKE/tidied"; exit 1' TERM; fi
  fi
  echo $$ >> "$FAKE/hung"; echo started > "$FAKE/hanging"; wait
}
case "$1" in
  --version) echo "Homebrew fake" ;;
  --prefix) if [[ $# -gt 1 ]]; then echo "$P/Cellar/lfrg/$V"; else echo "${FAKE_PREFIX:-$P}"; fi ;;
  --repository) echo "$P/Homebrew" ;;
  install)
    fail install
    hang install
    ca="$(sed -n 's/^cacert = "\(.*\)"$/\1/p' "$HOMEBREW_CURLRC")"; cp "$ca" "$FAKE/cacert-used"
    name="${@: -1}"; f="$P/Homebrew/Library/Taps/${name%/*/*}/homebrew-${name#*/}"; f="${f%/lfrg}"
    mkdir -p "$f/Formula"; touch "$f/Formula/lfrg.rb"
    if [[ -n "${FAKE_STRAY:-}" ]]; then  # connections that stay open and do not finish their handshake
      port="$(sed -n 's#.*https://127.0.0.1:\([0-9]*\)/.*#\1#p' "$f/Formula/lfrg.rb" | head -1)"
      exec 8<>"/dev/tcp/127.0.0.1/$port" 9<>"/dev/tcp/127.0.0.1/$port" || exit 1
      printf '\026\003\001' >&9; echo "stray connections" >> "$FAKE/calls"
    fi
    for url in $(grep -o 'https://[^"]*' "$f/Formula/lfrg.rb"); do
      curl --config "$HOMEBREW_CURLRC" -fsS -o /dev/null "$url" || { echo "fake brew: cannot fetch $url" >&2; exit 1; }
    done
    mkdir -p "$P/Cellar/lfrg/$V/bin" "$P/bin" "$P/opt"
    for f in LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt; do : > "$P/Cellar/lfrg/$V/$f"; done
    printf '#!/bin/sh
echo "lfrg %s"
' "${FAKE_BINVERSION:-$V}" > "$P/Cellar/lfrg/$V/bin/lfrg"
    chmod +x "$P/Cellar/lfrg/$V/bin/lfrg"
    ln -sf "$P/Cellar/lfrg/$V/bin/lfrg" "$P/bin/lfrg"; ln -sfn "$P/Cellar/lfrg/$V" "$P/opt/lfrg"
    if [[ -n "${FAKE_TRUST:-}" ]]; then mkdir -p "$(dirname "$HOME/$FAKE_TRUST")"; echo "$name" > "$HOME/$FAKE_TRUST"; fi ;;
  test) hang test; fail test ;;
  list) if [[ "${2:-}" == --formula ]]; then
          hang list; fail list
          if [[ -n "${FAKE_RACE:-}" ]]; then mkdir -p "$P/Homebrew/Library/Taps/$FAKE_RACE/Formula"; echo theirs > "$P/Homebrew/Library/Taps/$FAKE_RACE/Formula/lfrg.rb"; fi
          n=$(( $(cat "$FAKE/listn" 2>/dev/null || echo 0) + 1 )); echo $n > "$FAKE/listn"
          [[ "${FAKE_FAIL:-}" == list2 && $n == 2 ]] && { echo "fake brew: second list fails" >&2; exit 1; }
          [[ "${FAKE_LEAK:-}" == listed && $n == 2 ]] && echo lfrg
        fi
        if [[ "$2" == --versions ]]; then echo "lfrg $V"; elif [[ -d "$P/Cellar/lfrg" ]]; then echo lfrg; fi ;;
  info) printf '{"formulae":[{"name":"lfrg","versions":{"stable":"%s"}}]}
' "${FAKE_STABLE:-$V}" ;;
  uninstall) hang uninstall; fail uninstall
    if [[ "${FAKE_SLOW:-}" == uninstall ]]; then echo at > "$FAKE/at"; until [[ -e "$FAKE/go" ]]; do sleep 0.05; done; fi
    rm -f "$P/bin/lfrg" "$P/opt/lfrg"
    [[ "${FAKE_LEAK:-}" == cellar ]] || rm -rf "$P/Cellar/lfrg"
    echo "uninstalled" >> "$FAKE/calls" ;;
  untap) hang untap; fail untap
    [[ "${FAKE_LEAK:-}" == tap ]] || rm -rf "$P/Homebrew/Library/Taps/$(dirname "$2")/homebrew-$(basename "$2")" ;;
  untrust) [[ "${FAKE_LEAK:-}" == trust ]] || : > "$HOME/$FAKE_TRUST" ;;
  *) echo "fake brew: unexpected $*" >&2; exit 64 ;;
esac
"""

    STUB_GEN = r"""#!/usr/bin/env python3
import sys
a = dict(zip(sys.argv[1::2], sys.argv[2::2]))
if "GENFAIL" in open(a["--manifest"]).read():
    sys.exit("stub generator refuses")
base, v = a["--base-url"], a["--version"]
if "GENEXTERNAL" in open(a["--manifest"]).read():
    base = "https://example.invalid/v" + v
open(a["--out"], "w").write("".join(
    '  url "%s/lanternfish-client-%s-%s.tar.gz"\n' % (base, v, t)
    for t in ("aarch64-apple-darwin", "aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl")))
"""

    def setUp(self):
        import subprocess, tempfile
        self.td = tempfile.TemporaryDirectory()
        self.addCleanup(self.td.cleanup)
        d = pathlib.Path(self.td.name)
        self.d = d
        self.fake = d / "fake"
        (self.fake / "prefix").mkdir(parents=True)
        (self.fake / "calls").write_text("")
        brew = d / "fakebrew"
        brew.write_text(self.FAKE_BREW)
        brew.chmod(0o755)
        self.brew = brew
        self.rel = d / "release"
        self.rel.mkdir()
        (self.rel / "MANIFEST").write_text(f"lanternfish-release {self.V}\n")
        for t in self.TARGETS:
            (self.rel / f"lanternfish-client-{self.V}-{t}.tar.gz").write_bytes(b"archive " + t.encode())
        self.tap = d / "tap"
        (self.tap / "scripts").mkdir(parents=True)
        (self.tap / "scripts" / "gen-lfrg-formula.py").write_text(self.STUB_GEN)
        g = lambda *a: subprocess.run(["git", "-C", str(self.tap), "-c", "user.name=t", "-c", "user.email=t@t", *a],
                                      check=True, capture_output=True, text=True)
        g("init", "-q")
        g("add", ".")
        g("commit", "-q", "-m", "stub")
        self.commit = g("rev-parse", "HEAD").stdout.strip()
        self.tmp = d / "tmp"
        self.tmp.mkdir()
        self.trap = d / "pathbrew"
        self.trap.mkdir()
        (self.trap / "brew").write_text(f"#!/bin/sh\necho bare brew called >> {d}/BARE\nexit 0\n")
        (self.trap / "brew").chmod(0o755)

    @staticmethod
    def default_signals():
        """Run in the child before the script starts: a gate in the
        background, or under bash 3.2, hands these on ignored, and a script
        cannot trap a signal that was ignored when it started."""
        import signal
        for s in (signal.SIGINT, signal.SIGQUIT, signal.SIGTERM, signal.SIGHUP):
            signal.signal(s, signal.SIG_DFL)

    def run_script(self, *args, env=None, pipe=False, limit=120, script=HB_SCRIPT, after=None):
        """after: a point (see await_file) that the script must reach before
        its time limit starts."""
        import os, subprocess
        e = {"PATH": f"{self.trap}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin", "HOME": str(self.d / "realhome"),
             "TMPDIR": str(self.tmp), "LF_BREW": str(self.brew), "LF_BREW_PREFIX": str(self.fake / "prefix"), "FAKE": str(self.fake), "FAKE_V": self.V,
             "LANG": "C", "LF_BREW_THROWAWAY": "1"}
        e.update(env or {})
        e = {k: v for k, v in e.items() if v is not None}
        cmd = ["bash", str(script), *args]
        if pipe:  # the workflow's shape: bash -eo pipefail, then | tee
            cmd = ["bash", "-eo", "pipefail", "-c", 'bash "$0" "$@" 2>&1 | tee "$LOG"', str(HB_SCRIPT), *args]
            e["LOG"] = str(self.d / "log")
        p = subprocess.Popen(cmd, env=e, start_new_session=True,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                             preexec_fn=self.default_signals)
        try:
            if after:
                self.await_file(after, p)
            out, err = p.communicate(timeout=limit)
        except subprocess.TimeoutExpired as x:
            self.fail(f"the script did not end in {limit} s" + self.words(x.stdout, x.stderr))
        finally:
            if p.returncode is None:
                self.stop(p)
        return subprocess.CompletedProcess(cmd, p.returncode, out, err)

    def local(self, **kw):
        return self.run_script("local", "--release", str(self.rel), "--tap", str(self.tap),
                               "--tap-commit", self.commit, "--version", self.V, **kw)

    def published(self, **kw):
        return self.run_script("published", **kw)

    def out(self, r):
        return f"rc={r.returncode}\n{r.stdout}\n{r.stderr}"

    def test_the_script_is_there_and_strict(self):
        s = HB_SCRIPT.read_text()
        self.assertTrue(s.startswith("#!/usr/bin/env bash\n"))
        self.assertRegex(s, r"(?m)^set -euo pipefail$")
        m = re.search(r"(?ms)^cleanup\(\) \{.*?^\}\n", s)
        self.assertTrue(m, "no cleanup function")
        rest = s.replace(m.group(0), "")
        for l in rest.splitlines():
            if not l.lstrip().startswith("#"):
                self.assertNotRegex(l, r"\|\| *(true|:)\b", l)
        self.assertNotIn("set +e", s)
        code = "\n".join(l for l in s.splitlines() if not l.lstrip().startswith("#"))
        # always through the resolved path
        self.assertIsNone(re.search(r"(?m)(^|[;&|(]|\$\()\s*brew\s", code), "a bare brew")

    def test_local_install_passes_end_to_end(self):
        r = self.local()
        self.assertEqual(r.returncode, 0, self.out(r))
        self.assertIn(f"lfrg {self.V}", r.stdout)
        self.assertFalse((self.d / "BARE").exists(), "called a brew from PATH")
        calls = (self.fake / "calls").read_text()
        for sub in ("install ", "test ", "uninstall ", "untap "):
            self.assertIn(f"brew {sub}", calls)
        # every brew ran with a HOME of its own, and all of it is gone
        homes = set(re.findall(r"\(HOME=(.*)\)", calls))
        self.assertEqual(len(homes), 1)
        self.assertNotIn(str(self.d / "realhome"), homes)
        self.assertEqual(list(self.tmp.iterdir()), [], "left files in TMPDIR")
        self.assertEqual(list((self.fake / "prefix" / "Cellar").glob("lfrg*")), [])

    def system_roots(self, name="roots.pem"):
        import subprocess
        k, c = self.d / (name + ".key"), self.d / name
        subprocess.run(["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", str(k)], check=True, capture_output=True)
        subprocess.run(["openssl", "req", "-x509", "-new", "-key", str(k), "-out", str(c), "-days", "2", "-subj", "/CN=system-root"],
                       check=True, capture_output=True)
        return c

    def test_the_trust_file_holds_the_system_roots_and_the_throwaway_certificate(self):
        # a curl built on OpenSSL (macOS's brewed curl) trusts only the file
        # it is given, so a file with the throwaway certificate alone cuts
        # brew off from formulae.brew.sh
        roots = self.system_roots()
        r = self.local(env={"LF_SYSTEM_CA_FILES": f"{self.d}/nope.pem {roots}"})
        self.assertEqual(r.returncode, 0, self.out(r))
        used = (self.fake / "cacert-used").read_text()
        self.assertEqual(used.count("BEGIN CERTIFICATE"), 2, used)
        self.assertIn(roots.read_text().strip(), used)

    def test_no_system_roots_is_refused_before_anything_is_installed(self):
        r = self.local(env={"LF_SYSTEM_CA_FILES": f"{self.d}/nope.pem {self.d}/nor.crt"})
        self.assertEqual(r.returncode, 1, self.out(r))
        self.assertIn("system", r.stderr)
        calls = (self.fake / "calls").read_text()
        self.assertNotIn("brew install", calls)
        self.assertFalse((self.fake / "cacert-used").exists())
        self.assertEqual(list(self.tmp.iterdir()), [])

    def test_the_formula_points_at_the_local_server_only(self):
        r = self.local()
        self.assertEqual(r.returncode, 0, self.out(r))
        self.assertNotIn("server.py", r.stderr)  # bash reports a child that a signal ended
        urls = re.findall(r"https://\S+/lanternfish-client-\S+", r.stdout)
        self.assertTrue(urls, r.stdout)
        for u in urls:
            self.assertRegex(u, r"^https://127\.0\.0\.1:[0-9]+/v0\.0\.0/")

    def test_a_client_that_says_nothing_does_not_hold_up_the_install(self):
        r = self.local(env={"FAKE_STRAY": "1", "LF_BREW_TIMEOUT": "20"})
        self.assertEqual(r.returncode, 0, self.out(r))
        self.assertIn("stray connections", (self.fake / "calls").read_text())

    # The scripts with a local HTTPS server, and how each gives it its time limit.
    SERVERS = {
        "ops/release/homebrew-check.sh": r'(?m)^  python3 -I "\$W/server\.py" .* 0 "\$W/port" ([0-9]+) 2>',
        "ops/install/clean-machine.sh": r'(?m)^  python3 -I "\$W/server\.py" .* 0 "\$W/port" ([0-9]+) 2>',
        "ops/install/install-test.sh": r'(?m)^python3 -I "\$TMP/srv\.py" .* "\$SRVLOG" ([0-9]+) >',
    }

    def server_code(self, path):
        codes = re.findall(r"(?ms)<<'(PY|EOF)'\n((?:(?!^\1$).)*?ThreadingHTTPServer.*?)^\1$", (ROOT / path).read_text())
        self.assertEqual(len(codes), 1)
        return codes[0][1]

    def server(self, limit, path="ops/release/homebrew-check.sh"):
        """A script's HTTPS server alone, with a time limit of its own.
        Returns the process, its port and get(name)."""
        import http.client, os, ssl, subprocess, time
        code = self.server_code(path)
        d = self.d / ("server-" + pathlib.Path(path).stem)
        (d / "www").mkdir(parents=True)
        (d / "server.py").write_text(code)
        (d / "www" / "small").write_bytes(b"small")
        with open(d / "www" / "big", "wb") as f:
            f.truncate(32 << 20)
        for cmd in ("ecparam -name prime256v1 -genkey -noout -out key.pem",
                    "req -x509 -new -key key.pem -out cert.pem -days 2 -subj /CN=127.0.0.1 -addext subjectAltName=IP:127.0.0.1"):
            subprocess.run(["openssl", *cmd.split()], cwd=d, check=True, capture_output=True)
        # install-test.sh's prints its port, and keeps a list of the requests.
        prints = path == "ops/install/install-test.sh"
        with open(d / "log", "wb") as log, open(d / ("port" if prints else "printed"), "wb") as printed:
            p = subprocess.Popen([sys.executable, "-I", "server.py", "www", "cert.pem", "key.pem",
                                  *(["requests"] if prints else ["0", "port"]), str(limit)],
                                 cwd=d, stdout=printed, stderr=log)
        self.addCleanup(p.wait)
        self.addCleanup(p.kill)
        for _ in range(600):
            if (d / "port").exists() and (d / "port").read_text().endswith("\n"):
                break
            self.assertIsNone(p.poll(), (d / "log").read_text())
            time.sleep(0.05)
        port = int((d / "port").read_text())
        self.tls = ssl.create_default_context(cafile=str(d / "cert.pem"))
        def get(name):
            c = http.client.HTTPSConnection("127.0.0.1", port, timeout=15, context=self.tls)
            try:
                c.request("GET", "/" + name)
                return c.getresponse().read()
            finally:
                c.close()
        self.assertEqual(get("small"), b"small")
        return p, port, get

    def bad_clients(self, port):
        """One open connection of each kind that keeps a server waiting."""
        import socket
        def connect(first=b"", tls=False):
            s = socket.socket()
            self.addCleanup(s.close)
            s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
            s.settimeout(15)
            s.connect(("127.0.0.1", port))
            if tls:
                s = self.tls.wrap_socket(s, server_hostname="127.0.0.1")
                self.addCleanup(s.close)
            s.sendall(first)
            return s
        return {"silent": connect(), "half a handshake": connect(b"\x16\x03\x01"),
                "silent after the handshake": connect(tls=True),
                "half a request line": connect(b"GET /sm", tls=True),
                "half a request": connect(b"GET /small HTTP/1.1\r\nHost: x\r\n", tls=True),
                "reads nothing": connect(b"GET /big HTTP/1.1\r\n\r\n", tls=True)}

    def test_no_local_server_looks_up_a_name_as_it_starts(self):
        # Such a lookup can take longer than the scripts wait for the port.
        import select, subprocess
        d = self.d / "names"
        d.mkdir()
        for cmd in ("ecparam -name prime256v1 -genkey -noout -out key.pem",
                    "req -x509 -new -key key.pem -out cert.pem -days 2 -subj /CN=127.0.0.1"):
            subprocess.run(["openssl", *cmd.split()], cwd=d, check=True, capture_output=True)
        no_names = ("import os, socket\n"
                    "def lookup(*a):\n"
                    "    os.write(1, b'a name was looked up\\n')\n"
                    "    os._exit(1)\n"
                    "socket.getfqdn = socket.gethostbyaddr = socket.getnameinfo = lookup\n")
        for path, args in (("ops/release/homebrew-check.sh", ["0", "/dev/stdout", "30"]),
                           ("ops/install/clean-machine.sh", ["0", "/dev/stdout", "30"]),
                           ("ops/install/install-test.sh", ["log", "30"])):
            with self.subTest(script=path):
                p = subprocess.Popen([sys.executable, "-I", "-c", no_names + self.server_code(path), ".", "cert.pem", "key.pem", *args],
                                     cwd=d, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
                self.addCleanup(p.stdout.close)
                self.addCleanup(p.wait)
                self.addCleanup(p.kill)
                self.assertTrue(select.select([p.stdout], [], [], 60)[0], "no port")
                self.assertRegex(p.stdout.readline().decode(), r"^[0-9]+$")

    def test_a_server_serves_beside_clients_that_keep_it_waiting_and_drops_them(self):
        for path in self.SERVERS:
            with self.subTest(script=path):
                self.serves_beside_bad_clients(path)

    def serves_beside_bad_clients(self, path):
        import os, socket, time
        p, port, get = self.server(3, path)
        bad = self.bad_clients(port)
        self.assertEqual(get("small"), b"small")
        self.assertEqual(len(get("big")), 32 << 20)
        # This one goes on reading nothing: a byte sent to a server that has
        # closed is refused.
        s = bad.pop("reads nothing")
        with self.subTest(client="reads nothing"), socket.socket(fileno=os.dup(s.fileno())) as raw:
            end = time.monotonic() + 15
            with self.assertRaises(ConnectionError, msg="still connected"):
                while time.monotonic() < end:
                    raw.send(b"\0")
                    time.sleep(0.1)
        for name, s in bad.items():
            with self.subTest(client=name):
                try:
                    self.assertEqual(s.recv(1), b"")
                except socket.timeout:
                    self.fail("still connected")
                except OSError:  # a reset, or an end without TLS's goodbye
                    pass
        self.assertIsNone(p.poll())
        self.assertEqual(get("small"), b"small")
        given = re.search(self.SERVERS[path], (ROOT / path).read_text())
        self.assertTrue(given and 10 <= int(given.group(1)) <= 60, "the script gives the server no fit time limit")

    def test_a_download_may_last_longer_than_the_limit(self):
        # The limit is for each wait of the server, not for a connection: a
        # client that goes on reading is served to the end.
        for path in self.SERVERS:
            with self.subTest(script=path):
                self.reads_slowly(path)

    def reads_slowly(self, path):
        import socket, time
        # The limit is far above a pause, so that a standstill of this process
        # between two reads is not taken for the server's fault.
        limit, part, pause = 5, 65536, 0.2
        p, port, get = self.server(limit, path)
        s = socket.socket()
        self.addCleanup(s.close)
        # A small buffer: what the server has not sent yet is not here already.
        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, part)
        s.settimeout(15)
        s.connect(("127.0.0.1", port))
        s = self.tls.wrap_socket(s, server_hostname="127.0.0.1")
        self.addCleanup(s.close)
        s.sendall(b"GET /big HTTP/1.0\r\n\r\n")
        f = s.makefile("rb")
        self.addCleanup(f.close)
        self.assertRegex(f.readline(), rb"^HTTP/1\.[01] 200 ")
        while f.readline() not in (b"\r\n", b""):
            pass
        got = 0
        try:
            # A second more than the limit in pauses alone, each far shorter
            # than the limit: a limit for the whole connection would end it here.
            for _ in range(int((limit + 1) / pause)):
                got += len(f.read(part))
                time.sleep(pause)
            self.assertLess(got, 16 << 20, "most of it came in the slow part")
            while more := f.read(1 << 20):
                got += len(more)
        except OSError as x:
            self.fail(f"dropped after {got} bytes: {x}")
        self.assertEqual(got, 32 << 20, "the server ended the download")
        self.assertIsNone(p.poll())

    def test_every_local_server_binds_127_0_0_1(self):
        for path in self.SERVERS:
            with self.subTest(script=path):
                binds = re.findall(r"(?m)^\w+ = Server\(\((.*?), ", self.server_code(path))
                self.assertEqual(binds, ['"127.0.0.1"'])

    def other_addresses(self):
        """Addresses that this machine really has beside 127.0.0.1: on Linux
        all of 127.0.0.0/8 is its own, macOS has 127.0.0.1 alone there. And
        the address it would send from to another network, when it has one
        (nothing is sent to find it)."""
        import socket
        found = ["127.0.0.2"]
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            try:
                s.connect(("192.0.2.1", 9))
                found.append(s.getsockname()[0])
            except OSError:
                pass
        has = []
        for a in found:
            with socket.socket() as s:
                try:
                    s.bind((a, 0))
                except OSError:
                    continue
            if a != "127.0.0.1" and a not in has:
                has.append(a)
        return has

    def test_a_server_that_has_ended_is_not_waited_for_and_its_log_is_shown(self):
        import os, subprocess
        self.shim("python3", f"""#!/bin/sh
case "$2" in */server.py | */srv.py) echo "words of the server" >&2; exit 3 ;; esac
exec {sys.executable} "$@"
""")
        self.shim("sleep", '#!/bin/sh\necho x >>"$FAKE/slept"\nexec /bin/sleep "$@"\n')
        runs = {"ops/release/homebrew-check.sh": ["local", "--release", str(self.rel), "--tap", str(self.tap),
                                                  "--tap-commit", self.commit, "--version", self.V],
                "ops/install/clean-machine.sh": ["--release", str(self.rel), "--throwaway-key", "host"],
                "ops/install/install-test.sh": ["--shell", "/bin/sh"]}
        self.assertEqual(list(runs), list(self.SERVERS))
        if os.getuid() == 0:  # the two others refuse root
            runs = {k: v for k, v in runs.items() if k.startswith("ops/release/")}
        for path, args in runs.items():
            with self.subTest(script=path):
                (self.fake / "slept").write_text("")
                r = self.run_script(*args, script=ROOT / path)
                self.assertNotEqual(r.returncode, 0, self.out(r))
                self.assertIn("HTTPS server did not start", r.stderr, self.out(r))
                self.assertIn("words of the server\n", r.stderr)
                self.assertLess((self.fake / "slept").read_text().count("x"), 50, "it waited for the server")
                self.assertEqual(list(self.tmp.iterdir()), [], "left files in TMPDIR")

    def test_the_server_outlives_resets_and_many_idle_connections(self):
        import socket, struct
        p, port, get = self.server(60)
        # No connection by another address of this machine. That the address
        # is 127.0.0.1 is in test_every_local_server_binds_127_0_0_1.
        for other in self.other_addresses():
            with self.assertRaises(OSError, msg=f"listens on more than 127.0.0.1: on {other}"):
                socket.create_connection((other, port), timeout=2).close()
        for tls in (False, True) * 10:
            s = socket.create_connection(("127.0.0.1", port), timeout=15)
            if tls:
                s = self.tls.wrap_socket(s, server_hostname="127.0.0.1")
                s.sendall(b"GET /big HTTP/1.1\r\n\r\n")
            s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            s.close()  # a reset
        for _ in range(100):
            self.addCleanup(socket.create_connection(("127.0.0.1", port), timeout=15).close)
        self.assertEqual(get("small"), b"small")
        self.assertIsNone(p.poll())

    def test_the_server_ends_at_once_with_connections_open(self):
        import signal
        p, port, get = self.server(300)
        self.bad_clients(port)
        self.assertEqual(get("small"), b"small")  # so the others have their threads
        p.send_signal(signal.SIGUSR1)
        self.assertEqual(p.wait(timeout=15), 0)

    def test_failures_fail_the_script_and_the_pipe(self):
        cases = [
            ({"FAKE_FAIL": "install"}, "install"),
            ({"FAKE_FAIL": "test"}, "test"),
            ({"FAKE_FAIL": "uninstall"}, "uninstall"),
            ({"FAKE_FAIL": "untap"}, "untap"),
            ({"FAKE_BINVERSION": "9.9.9"}, "version"),
            ({"FAKE_LEAK": "cellar"}, "left"),
            ({"FAKE_LEAK": "tap"}, "left"),
            ({"FAKE_PREFIX": "/nonexistent-elsewhere"}, "prefix"),
        ]
        for env, what in cases:
            for pipe in (False, True):
                with self.subTest(env=env, pipe=pipe):
                    r = self.local(env=env, pipe=pipe)
                    self.assertNotEqual(r.returncode, 0, self.out(r))
                    self.assertEqual(list(self.tmp.iterdir()), [], "left files in TMPDIR")

    def test_a_hanging_brew_is_killed_and_fails(self):
        r = self.local(env={"FAKE_HANG": "install", "LF_BREW_TIMEOUT": "3"})
        self.assertEqual(r.returncode, 124, self.out(r))
        self.assertLess(self.since("hanging"), 60)
        self.assertIn("TIMEOUT", r.stderr)
        # brew's child (the sleep) is killed with it
        pids = (self.fake / "hung").read_text().split()
        for pid in pids:
            self.assertTrue(self.gone(int(pid)), "still running after the end")
        self.assertEqual(list(self.tmp.iterdir()), [])

    def test_every_brew_call_has_a_time_limit(self):
        code = "\n".join(l for l in HB_SCRIPT.read_text().splitlines() if not l.lstrip().startswith("#"))
        self.assertIsNone(re.search(r'"\$BREW" +[a-z-]', code), "a brew call without hb SECONDS")
        self.assertIsNone(re.search(r'\bhb +(?![0-9])', code.replace("hb() {", "")), "hb without seconds")
        # bash puts a trap off until a $(...) ends
        self.assertIsNone(re.search(r'\$\( *(hb|limited)\b', code), "a brew call in $(...)")

    # --- R161 review round: never touch what this run did not make -----------------
    def tap_dir(self, name):
        owner, repo = name.split("/")
        return self.fake / "prefix" / "Homebrew" / "Library" / "Taps" / owner / f"homebrew-{repo}"

    def made_calls(self):
        return [l.split(" (HOME")[0] for l in (self.fake / "calls").read_text().splitlines()]

    def test_no_opt_in_refuses_before_any_call_or_write(self):
        for env in ({"LF_BREW_THROWAWAY": None},
                    {"LF_BREW_THROWAWAY": None, "GITHUB_ACTIONS": "true"},
                    {"LF_BREW_THROWAWAY": None, "GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "self-hosted"},
                    {"LF_BREW_THROWAWAY": "yes"}):
            for mode in ("local", "published"):
                with self.subTest(env=env, mode=mode):
                    r = self.local(env=env) if mode == "local" else self.published(env=env)
                    self.assertEqual(r.returncode, 2, self.out(r))
                    self.assertEqual((self.fake / "calls").read_text(), "")
                    self.assertEqual(list(self.tmp.iterdir()), [])
        r = self.local(env={"LF_BREW_THROWAWAY": None, "GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted"})
        self.assertEqual(r.returncode, 0, self.out(r))

    def test_an_existing_tap_is_refused_and_left_alone(self):
        for name, run in (("lf-ci/local", self.local), ("stillglow-dev/tap", self.published)):
            for env in ({}, {"FAKE_FAIL": "untap"}):
                with self.subTest(tap=name, env=env):
                    d = self.tap_dir(name)
                    (d / "Formula").mkdir(parents=True, exist_ok=True)
                    (d / "Formula" / "lfrg.rb").write_text("mine")
                    (self.fake / "calls").write_text("")
                    r = run(env=env)
                    self.assertNotEqual(r.returncode, 0, self.out(r))
                    self.assertEqual((d / "Formula" / "lfrg.rb").read_text(), "mine")
                    for c in self.made_calls():
                        self.assertNotRegex(c, r"^brew (untap|uninstall|install|test)", c)
                    import shutil
                    shutil.rmtree(d)

    def test_an_installed_lfrg_is_refused_and_not_uninstalled(self):
        (self.fake / "prefix" / "Cellar" / "lfrg").mkdir(parents=True)
        r = self.local()
        self.assertNotEqual(r.returncode, 0, self.out(r))
        self.assertTrue((self.fake / "prefix" / "Cellar" / "lfrg").is_dir())
        for c in self.made_calls():
            self.assertNotRegex(c, r"^brew (untap|uninstall|install)", c)

    def test_a_tap_that_will_not_untap_is_reported_and_never_removed_by_hand(self):
        r = self.local(env={"FAKE_FAIL": "untap"})
        self.assertNotEqual(r.returncode, 0, self.out(r))
        self.assertTrue(self.tap_dir("lf-ci/local").is_dir(), "the script removed a tap directory itself")
        self.assertIn("would not untap", r.stderr)

    def test_an_interrupt_at_each_stage_undoes_only_what_this_run_made(self):
        import os, signal, subprocess
        for stage, made_tap, installed in (("list", False, False), ("install", True, True), ("test", True, True)):
            with self.subTest(stage=stage):
                for f in ("calls", "hanging", "hung", "listn"):
                    (self.fake / f).unlink(missing_ok=True)
                (self.fake / "calls").write_text("")
                e = {"PATH": f"{self.trap}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin", "HOME": str(self.d / "realhome"),
                     "TMPDIR": str(self.tmp), "LF_BREW": str(self.brew), "LF_BREW_PREFIX": str(self.fake / "prefix"),
                     "FAKE": str(self.fake), "FAKE_V": self.V, "LANG": "C", "LF_BREW_THROWAWAY": "1", "FAKE_HANG": stage}
                p = subprocess.Popen(["bash", str(HB_SCRIPT), "local", "--release", str(self.rel), "--tap", str(self.tap),
                                      "--tap-commit", self.commit, "--version", self.V], env=e, start_new_session=True,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                     preexec_fn=self.default_signals)
                try:
                    self.await_file("hanging", p)
                    os.killpg(p.pid, signal.SIGTERM)
                    p.communicate(timeout=60)
                except subprocess.TimeoutExpired as x:
                    self.fail("did not stop on SIGTERM" + self.words(x.stdout, x.stderr))
                finally:
                    self.stop(p)
                self.assertNotEqual(p.returncode, 0)
                calls = self.made_calls()
                targets = [c for c in calls if re.match(r"^brew (untap|uninstall)", c)]
                for c in targets:
                    self.assertRegex(c, r"^brew (untap lf-ci/local|uninstall --force lfrg)$", c)
                self.assertEqual(any("untap" in c for c in targets), made_tap, calls)
                self.assertEqual(any("uninstall" in c for c in targets), installed, calls)
                if not made_tap:
                    self.assertEqual(targets, [])
                self.assertEqual(list(self.tmp.iterdir()), [], "left files in TMPDIR")
                import shutil
                shutil.rmtree(self.fake / "prefix", ignore_errors=True)
                (self.fake / "prefix").mkdir()

    # Stands in for python3 on PATH and stops the script's time-limit helper
    # at one point of one brew call: writes the file `at`, waits for `go`.
    #   started  the brew has just been started
    #   waiting  the helper is inside a wait for the brew: at the call that
    #            this Python waits with (before 3.15 waitpid, in a loop; from
    #            3.15 a pidfd or a kqueue, where the system has one)
    #   reaping  the same, at waitpid: Popen holds its lock there. From 3.15
    #            that loop is what is left without a pidfd and a kqueue
    #   forked   the brew's process is there, with the signal handling the
    #            helper gives it, but has no session of its own yet
    STOPPING_PYTHON = r"""#!%s -I
import os, runpy, select, subprocess, sys, time
if not (len(sys.argv) > 2 and sys.argv[2].endswith("/tlimit.py") and os.environ["STOP_CALL"] in sys.argv):
    os.execv(sys.executable, [sys.executable] + sys.argv[1:])
sys.argv = sys.argv[2:]
fake = os.environ["FAKE"]
def stop():
    open(fake + "/at", "w").close()
    while not os.path.exists(fake + "/go"):
        time.sleep(0.02)
if os.environ["STOP_AT"] == "started":
    init = subprocess.Popen.__init__
    def stopping_init(self, *a, **k):
        init(self, *a, **k)
        stop()
    subprocess.Popen.__init__ = stopping_init
elif os.environ["STOP_AT"] == "forked":
    popen = subprocess.Popen
    first = "import os, sys, time\n" \
            "open(os.environ['FAKE'] + '/at', 'w').close()\n" \
            "while not os.path.exists(os.environ['FAKE'] + '/go'): time.sleep(0.02)\n" \
            "os.setsid()\nos.execv(sys.argv[1], sys.argv[1:])"
    subprocess.Popen = lambda cmd, start_new_session: popen([sys.executable, "-I", "-c", first] + cmd)
else:
    stopped = []
    def stopping(module, name):
        call = getattr(module, name, None)
        def stopping_call(*a):
            if not stopped:
                stopped.append(1)
                stop()
            return call(*a)
        if call:
            setattr(module, name, stopping_call)
    stopping(os, "waitpid")
    if os.environ["STOP_AT"] == "waiting":
        stopping(os, "pidfd_open")
        stopping(select, "kqueue")
    else:
        subprocess._CAN_USE_PIDFD_OPEN = subprocess._CAN_USE_KQUEUE = False
runpy.run_path(sys.argv[0], run_name="__main__")
"""

    def shim(self, name, text):
        (self.trap / name).write_text(text)
        (self.trap / name).chmod(0o755)

    @staticmethod
    def words(out, err):
        """What a script said, for the message of a failure."""
        text = [t.decode(errors="replace") if isinstance(t, bytes) else t or "" for t in (out, err)]
        return "\n--- its output so far\n%s\n--- its errors so far\n%s" % tuple(text)

    def await_file(self, name, p, looks=1200, rounds=10):
        """Waits until the script p has reached a point. When it ends before
        that, or does not get there, the failure says what it did.
        A busy machine can make the script a hundred times slower: after each
        round of looks (a minute) the wait goes on if the script did anything
        in it. The rounds have an end for a script that goes round in a loop."""
        import time
        before = self.progress(p)
        for _ in range(rounds):
            for _ in range(looks):
                ended = p.poll() is not None  # looked at first: it may reach the point and end
                if (self.fake / name).exists():
                    return
                if ended:
                    self.fail(f"ended with {p.returncode} before the point ({name})" + self.so_far(p))
                time.sleep(0.05)
            now = self.progress(p)
            if now == before:
                break
            before = now
        self.fail(f"never reached the point ({name}); it still runs" + self.so_far(p))

    def progress(self, p):
        """What changes while a script does something: the size of its output,
        the brew calls it made, its processes and their CPU time."""
        import array, fcntl, termios
        said = []
        for f in (p.stdout, p.stderr):
            size = array.array("i", [0])
            if not f.closed:
                fcntl.ioctl(f.fileno(), termios.FIONREAD, size)  # nothing is read: so_far shows it
            said.append(size[0])
        # Whole seconds of CPU time: macOS's ps shows hundredths, and a helper
        # that only looks whether its child still runs uses a few of them a minute.
        import re
        cpu = [re.sub(r"^(\s*\d+\s+[\d:-]+)[.,]\d+", r"\1", line) for line in self.running("pid,time,args")]
        return said, (self.fake / "calls").read_text(), cpu

    def so_far(self, p):
        """The output of a script that may still run, the brew calls it made
        and the processes of this test."""
        import os, subprocess
        said = []
        for f in (p.stdout, p.stderr):
            text = b""
            if not f.closed:
                os.set_blocking(f.fileno(), False)
                try:
                    while part := os.read(f.fileno(), 65536):
                        text += part
                except BlockingIOError:
                    pass
            said.append(text)
        return (self.words(*said) + "\n--- brew calls\n" + (self.fake / "calls").read_text() +
                "--- processes (pid, parent, group, state)\n" + "\n".join(self.running()))

    def running(self, columns="pid,ppid,pgid,stat,args"):
        """The processes that name this test's directory."""
        import subprocess
        # -ww: without a terminal macOS's ps cuts a line at 79 columns. A
        # process of someone else may have a name that is no UTF-8.
        ps = subprocess.run(["ps", "-A", "-ww", "-o", columns], capture_output=True).stdout
        return [l for l in ps.decode(errors="replace").splitlines() if str(self.d) in l]

    def hung(self):
        return [int(x) for x in (self.fake / "hung").read_text().split()] if (self.fake / "hung").exists() else []

    def stop(self, p):
        """Ends a script and all that it started. One that a failed test
        leaves running is asked first: only the script reaches a brew that is
        not in `hung`, which has a session of its own."""
        import os, signal, time
        if p.poll() is None:
            for name in ("go", "read"):  # a fake that waits for the test goes on
                (self.fake / name).write_text("")
            for s in (signal.SIGTERM, signal.SIGINT, 0):  # one of them may be ignored
                for _ in range(300 if s == 0 else 1):
                    p.poll()
                    try:
                        os.killpg(p.pid, s)
                    except (ProcessLookupError, PermissionError):
                        break
                    time.sleep(0.05)
        for kill, pid in [(os.killpg, p.pid)] + [(os.kill, x) for x in self.hung()]:
            try:
                kill(pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        self.collected(p)

    def collected(self, p, limit=10):
        """The end of a killed script. Something that was not killed with it
        may still hold its output: that must not hang the test."""
        import subprocess
        try:
            if not p.stdout.closed:
                p.communicate(timeout=limit)
        except subprocess.TimeoutExpired:
            p.stdout.close()
            p.stderr.close()
            p.wait(timeout=limit)

    def since(self, name):
        """The seconds since a file of the fake brew was last written."""
        import time
        return time.time() - (self.fake / name).stat().st_mtime

    def gone(self, pid):
        import os, time
        for _ in range(100):  # the first process may take a moment to collect it
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return True
            time.sleep(0.05)
        return False

    def undo_calls(self):
        return [c for c in self.made_calls() if re.match(r"^(brew (untap|uninstall)|uninstalled)", c)]

    def interrupted(self, env, drive, mode="local", ignored=None):
        """Runs the script in a process group of its own, calls drive(p),
        then requires that it ends, that nothing it started still runs or
        holds its output, and that no tap, keg or temporary file is left.
        ignored: a signal the caller ignores."""
        import shutil, subprocess
        e = {"PATH": f"{self.trap}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin", "HOME": str(self.d / "realhome"),
             "TMPDIR": str(self.tmp), "LF_BREW": str(self.brew), "LF_BREW_PREFIX": str(self.fake / "prefix"),
             "FAKE": str(self.fake), "FAKE_V": self.V, "LANG": "C", "LF_BREW_THROWAWAY": "1", **env}
        for f in ("at", "go", "hanging", "hung", "listn", "tidied", "sent"):
            (self.fake / f).unlink(missing_ok=True)
        (self.fake / "calls").write_text("")
        for d in (self.tmp, self.fake / "prefix"):  # nothing of an earlier subtest
            shutil.rmtree(d)
            d.mkdir()
        cmd = ["bash", str(HB_SCRIPT), mode]
        if mode == "local":
            cmd += ["--release", str(self.rel), "--tap", str(self.tap), "--tap-commit", self.commit, "--version", self.V]
        if ignored:
            cmd = ["bash", "-c", f"trap '' {ignored}; exec \"$@\"", "sh"] + cmd
        p = subprocess.Popen(cmd, env=e, start_new_session=True,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                             preexec_fn=self.default_signals)
        try:
            drive(p)
            out, err = ("", "") if p.stdout.closed else p.communicate(timeout=60)
            p.wait(timeout=60)
        except subprocess.TimeoutExpired as x:
            self.fail("did not stop on the signal" + self.words(x.stdout, x.stderr))
        finally:
            alive = [] if p.returncode is None else [x for x in self.hung() if not self.gone(x)]
            self.stop(p)
        self.assertEqual(alive, [], "still running after the end")
        self.assertNotEqual(p.returncode, 0, out + err)
        self.assertNotIn("still at", err, "said that the tap is left")
        self.assertEqual(list(self.tmp.iterdir()), [], "left files in TMPDIR")
        for name in ("lf-ci/local", "stillglow-dev/tap"):
            self.assertFalse(self.tap_dir(name).exists(), "left the tap")
        self.assertFalse((self.fake / "prefix" / "Cellar" / "lfrg").exists(), "left the keg")
        return p.returncode

    def signals(self):
        import signal
        return ((signal.SIGTERM, 143), (signal.SIGINT, 130), (signal.SIGHUP, 143))

    def stopped_helper(self, at):
        import os, time
        self.shim("python3", self.STOPPING_PYTHON % sys.executable)
        for call in ("list", "install"):
            for sig, rc in self.signals():
                with self.subTest(call=call, sig=sig):
                    def drive(p):
                        self.await_file("at", p)
                        self.await_file("hanging", p)
                        os.killpg(p.pid, sig)
                        time.sleep(0.3)  # the helper takes the signal at this point
                        # Nothing is undone while the helper and its brew are there.
                        self.assertIsNone(p.poll())
                        self.assertEqual(self.undo_calls(), [])
                        self.assertNotEqual(list(self.tmp.iterdir()), [])
                        (self.fake / "go").write_text("")
                    self.assertEqual(self.interrupted({"FAKE_HANG": call, "STOP_CALL": call, "STOP_AT": at}, drive), rc)

    def test_a_signal_right_after_a_brew_is_started_stops_that_brew(self):
        # The brew has a session of its own: when the helper ended without
        # stopping it, it ran on and held the output open.
        self.stopped_helper("started")

    def test_a_signal_while_the_helper_waits_does_not_lock_it(self):
        self.stopped_helper("waiting")

    def test_a_signal_while_the_helper_collects_the_brew_does_not_lock_it(self):
        self.stopped_helper("reaping")

    def test_a_signal_to_the_script_alone_ends_it(self):
        import os
        for sig, rc in self.signals():
            with self.subTest(sig=sig):
                def drive(p):
                    self.await_file("hanging", p)
                    os.kill(p.pid, sig)
                self.assertEqual(self.interrupted({"FAKE_HANG": "install"}, drive), rc)

    def test_a_signal_as_a_directory_is_made_leaves_none(self):
        # The real tool makes the directory, then the signal reaches the
        # whole group before the script can note that it is there.
        import shutil
        for tool, want in (("mktemp", "-d"), ("mkdir", "/homebrew-local")):
            real = shutil.which(tool, path="/usr/bin:/bin")
            for sig, rc in self.signals():
                with self.subTest(tool=tool, sig=sig):
                    self.shim(tool, f'#!/bin/sh\n{real} "$@" || exit\ncase "$*" in *{want}*) kill -{int(sig)} 0; sleep 0.2 ;; esac\n')
                    self.assertEqual(self.interrupted({}, lambda p: None), rc)
            (self.trap / tool).unlink()

    def test_a_second_signal_does_not_cut_the_cleanup_short(self):
        import os, time
        for sig, rc in self.signals():
            with self.subTest(sig=sig):
                def drive(p):
                    self.await_file("hanging", p)
                    os.killpg(p.pid, sig)
                    self.await_file("at", p)
                    os.killpg(p.pid, sig)
                    time.sleep(0.3)
                    (self.fake / "go").write_text("")
                self.assertEqual(self.interrupted({"FAKE_HANG": "test", "FAKE_SLOW": "uninstall"}, drive), rc)
                self.assertEqual(self.undo_calls(), ["brew uninstall --force lfrg", "uninstalled", "brew untap lf-ci/local"])

    def test_a_signal_as_the_cleanup_starts_a_brew_does_not_stop_that_brew(self):
        # The signal reaches the group while the brew's process is still in it.
        import os, signal, time
        self.shim("python3", self.STOPPING_PYTHON % sys.executable)
        for call in ("uninstall", "untap"):
            for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                with self.subTest(call=call, sig=sig):
                    def drive(p):
                        self.await_file("hanging", p)
                        os.kill(p.pid, signal.SIGTERM)
                        self.await_file("at", p)
                        os.killpg(p.pid, sig)
                        time.sleep(0.3)
                        (self.fake / "go").write_text("")
                    self.assertEqual(self.interrupted({"FAKE_HANG": "test", "STOP_CALL": call, "STOP_AT": "forked"}, drive), 143)

    def test_a_time_limit_holds_when_nobody_reads_the_output(self):
        def drive(p):
            self.await_file("hanging", p)
            p.stdout.close()
            p.stderr.close()
        rc = self.interrupted({"FAKE_HANG": "install", "LF_BREW_TIMEOUT": "3"}, drive)
        self.assertEqual(rc, 124)

    def test_a_cleanup_with_nobody_to_read_its_words_goes_on(self):
        # The keg stays and is spoken of; the tap must go all the same.
        def drive(p):
            self.await_file("hanging", p)
            p.stdout.close()
            p.stderr.close()
            p.terminate()
        with self.assertRaisesRegex(AssertionError, "left the keg"):  # and nothing before it: no file, no tap
            self.interrupted({"FAKE_HANG": "test", "FAKE_FAIL": "uninstall"}, drive)
        self.assertEqual(self.undo_calls(), ["brew uninstall --force lfrg", "brew untap lf-ci/local"])

    def test_a_keg_that_will_not_go_is_reported_with_the_command(self):
        import shutil
        for env in ({"FAKE_FAIL": "uninstall"}, {"FAKE_HANG": "uninstall", "LF_BREW_TIMEOUT": "3"}):
            with self.subTest(env=env):
                r = self.local(env=env)
                self.assertNotEqual(r.returncode, 0, self.out(r))
                keg = self.fake / "prefix" / "Cellar" / "lfrg"
                self.assertTrue(keg.is_dir())
                self.assertIn(f"lfrg is still at {keg}", r.stderr)
                self.assertIn(f"{self.brew} uninstall --force lfrg", r.stderr)
                self.assertFalse(self.tap_dir("lf-ci/local").exists(), "left the tap")
                self.assertEqual(list(self.tmp.iterdir()), [], "left files in TMPDIR")
                shutil.rmtree(self.fake / "prefix")
                (self.fake / "prefix").mkdir()
        # Nothing was installed: nothing is said to be left.
        r = self.local(env={"FAKE_FAIL": "install"})
        self.assertNotIn("still at", r.stderr)

    def test_a_tap_whose_untap_hangs_is_reported_and_the_temporary_directory_goes(self):
        r = self.local(env={"FAKE_HANG": "untap", "LF_BREW_TIMEOUT": "3"})
        self.assertEqual(r.returncode, 124, self.out(r))
        self.assertIn(f"{self.brew} untap lf-ci/local", r.stderr)
        self.assertEqual(list(self.tmp.iterdir()), [], "left files in TMPDIR")

    def test_these_tests_do_not_depend_on_the_callers_signals(self):
        import os, signal
        for s in (signal.SIGINT, signal.SIGQUIT, signal.SIGTERM, signal.SIGHUP):
            self.addCleanup(signal.signal, s, signal.signal(s, signal.SIG_IGN))
        for sig, rc in self.signals():
            with self.subTest(sig=sig):
                def drive(p):
                    self.await_file("hanging", p)
                    os.kill(p.pid, sig)
                self.assertEqual(self.interrupted({"FAKE_HANG": "install"}, drive), rc)

    def test_a_background_child_that_will_not_stop_is_killed(self):
        import os, signal
        self.shim("python3", f"""#!/bin/sh
case "$2" in */server.py) echo $$ >>"$FAKE/hung"; trap '' USR1; echo 1 >"$7"; exec sleep 300 ;; esac
exec {sys.executable} "$@"
""")
        self.shim("sleep", '#!/bin/sh\n[ "$1" != 0.1 ] || set -- 0.001\nexec /bin/sleep "$@"\n')  # the 60 s, shorter
        def drive(p):
            self.await_file("hanging", p)
            os.kill(p.pid, signal.SIGTERM)
        self.assertEqual(self.interrupted({"FAKE_HANG": "install"}, drive), 143)

    def test_two_signals_at_once_undo_one_step_after_the_other(self):
        # Both signals are pending when the cleanup starts: the script is
        # stopped while they are sent, inside the python3 that reads the version.
        import os, signal, time
        self.shim("python3", f"""#!/bin/sh
if [ "$2" = -c ]; then : >"$FAKE/reading"; until [ -e "$FAKE/read" ]; do sleep 0.02; done; fi
exec {sys.executable} "$@"
""")
        for first, second in (("TERM", "HUP"), ("TERM", "INT"), ("INT", "HUP")):
            with self.subTest(first=first, second=second):
                for f in ("reading", "read"):
                    (self.fake / f).unlink(missing_ok=True)
                def drive(p):
                    self.await_file("reading", p)
                    os.kill(p.pid, signal.SIGSTOP)
                    os.waitpid(p.pid, os.WUNTRACED)
                    for s in (first, second):
                        os.kill(p.pid, getattr(signal, "SIG" + s))
                    os.kill(p.pid, signal.SIGCONT)
                    (self.fake / "read").write_text("")
                    self.await_file("at", p)  # the uninstall runs
                    time.sleep(0.3)
                    self.assertEqual(self.undo_calls(), ["brew uninstall --force lfrg"])
                    (self.fake / "go").write_text("")
                rc = self.interrupted({"FAKE_SLOW": "uninstall"}, drive, mode="published")
                self.assertIn(rc, (130, 143))
                self.assertEqual(self.undo_calls(),
                                 ["brew uninstall --force lfrg", "uninstalled", "brew untap stillglow-dev/tap"])

    def test_a_signal_that_the_caller_ignores_does_not_end_or_slow_the_run(self):
        import os, signal, time
        for mode, name, end, want in (("local", "TERM", signal.SIGINT, 130), ("published", "TERM", signal.SIGINT, 130),
                                      ("local", "HUP", signal.SIGTERM, 143), ("local", "INT", signal.SIGTERM, 143)):
            with self.subTest(mode=mode, ignored=name):
                def drive(p):
                    self.await_file("hanging", p)
                    os.killpg(p.pid, getattr(signal, "SIG" + name))  # the run goes on
                    time.sleep(0.5)
                    self.assertEqual(self.undo_calls(), [])
                    self.t0 = time.monotonic()
                    os.kill(p.pid, end)
                self.assertEqual(self.interrupted({"FAKE_HANG": "test"}, drive, mode=mode, ignored=name), want)
                self.assertLess(time.monotonic() - self.t0, 30)

    def test_a_signal_as_a_child_is_started_stops_that_child(self):
        # Before the script notes the child's id. BASH_ENV sets a DEBUG trap
        # that waits until the child runs, then sends the signal to the script
        # right before that command.
        env = self.d / "bash_env"
        env.write_text("""set -T
trap '[[ "$BASH_COMMAND" != "$SIG_BEFORE" || "$*" != *"$SIG_ARG"* || -e "$FAKE/sent" ]] || {
  eval "ready=$READY"; until [[ -s "$ready" ]]; do sleep 0.02; done; : >"$FAKE/sent"; kill -s "$SIG" $$; }' DEBUG
""")
        for before, arg, ready in (("LIM_PID=$!", "install", "$FAKE/hanging"), ("SRV_PID=$!", "", "$W/port")):
            for sig, rc in self.signals():
                with self.subTest(before=before, sig=sig):
                    got = self.interrupted({"BASH_ENV": str(env), "SIG_BEFORE": before, "SIG_ARG": arg, "READY": ready,
                                            "SIG": sig.name[3:], "FAKE_HANG": "install"}, lambda p: self.await_file("sent", p))
                    self.assertEqual(got, rc)

    def test_a_brew_that_is_stopped_can_tidy_up_first(self):
        import os, signal
        def drive(p):
            self.await_file("hanging", p)
            if not limit:
                os.killpg(p.pid, signal.SIGTERM)
        for limit, rc in (({}, 143), ({"LF_BREW_TIMEOUT": "3"}, 124)):
            with self.subTest(limit=limit):
                self.assertEqual(self.interrupted({"FAKE_HANG": "install", "FAKE_TIDY": "1", **limit}, drive), rc)
                self.assertTrue((self.fake / "tidied").exists(), "killed without a chance to tidy up")

    def test_a_point_that_is_not_reached_is_reported_with_what_the_script_did(self):
        def drive(p):
            try:
                self.await_file("hanging", p)
            finally:
                self.late = self.since("calls")  # the untap is the last that the script does
        with self.assertRaisesRegex(AssertionError, r"(?s)ended with 1 before the point \(hanging\).*so far.*tap lf-ci/local at"
                                                    r".*fake brew: install fails.*brew untap lf-ci/local"):
            self.interrupted({"FAKE_FAIL": "install", "FAKE_HANG": "test"}, drive)
        self.assertLess(self.late, 25)  # at once, not after every look
        def drive(p):
            self.await_file("hanging", p)
            with unittest.mock.patch.dict("os.environ", COLUMNS="79"):  # the width macOS's ps takes without a terminal
                self.await_file("never", p, looks=5)
        with self.assertRaisesRegex(AssertionError, r"(?s)never reached the point \(never\); it still runs.*tap lf-ci/local at"
                                                    r".*brew install lf-ci/local/lfrg.*processes.*tlimit\.py 900 "):
            self.interrupted({"FAKE_HANG": "install"}, drive)

    def test_a_script_that_does_nothing_is_given_up_after_one_round(self):
        import subprocess
        p = subprocess.Popen([sys.executable, "-I", "-c", "import time\nprint('x', flush=True)\ntime.sleep(300)", str(self.d)],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(p.communicate)
        self.addCleanup(p.kill)
        p.stdout.read(2)  # it has started, and sleeps
        looked, poll = [], p.poll
        p.poll = lambda: looked.append(1) or poll()
        with self.assertRaisesRegex(AssertionError, "never reached the point"):
            self.await_file("never", p, looks=3)
        self.assertEqual(len(looked), 3)  # the looks of one round

    def test_a_point_reached_as_the_script_ends_counts(self):
        class Ends:  # runs at the first look, has reached the point and ended at the second
            returncode, stdout, stderr = None, io.BytesIO(), io.BytesIO()
            def poll(p):
                if looks:
                    (self.fake / "sent").write_text("")
                    p.returncode = 0
                looks.append(1)
                return p.returncode
        looks = []
        Ends.stdout.close()  # the wait looks at what the script has said
        Ends.stderr.close()
        self.await_file("sent", Ends())
        self.assertEqual(len(looks), 2)

    def test_a_slow_script_is_waited_for_and_one_that_stands_still_is_not(self):
        import subprocess, time
        # One look a round: the point comes in the fifth, after a call in each.
        looked = []
        class Slow:
            returncode, stdout, stderr = None, io.BytesIO(), io.BytesIO()
            def poll(p):
                looked.append(1)
                with open(self.fake / "calls", "a") as f:
                    f.write("brew call\n")
                if len(looked) == 5:
                    (self.fake / "sent").write_text("")
        Slow.stdout.close()
        Slow.stderr.close()
        self.await_file("sent", Slow(), looks=1)
        self.assertEqual(len(looked), 5)
        looked.clear()
        with self.assertRaisesRegex(AssertionError, "never reached the point"):
            self.await_file("never", Slow(), looks=1, rounds=4)  # a loop without an end
        self.assertEqual(len(looked), 4)
        # Output that nobody has read yet, and CPU time, are progress; a sleep is none.
        def seen(code):
            p = subprocess.Popen([sys.executable, "-I", "-c", code, str(self.d)], stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            self.addCleanup(p.communicate)
            self.addCleanup(p.kill)
            return p
        p = seen("import sys\nsys.stdin.read(1)\nprint('x', flush=True)\nsys.stdin.read()")
        self.assertEqual(self.progress(p)[0], [0, 0])
        p.stdin.write(b"1")
        p.stdin.flush()
        self.comes(lambda: self.progress(p)[0] == [2, 0])
        self.assertEqual(p.stdout.read(2), b"x\n")  # still there
        p = seen("print('x', flush=True)\nwhile True: pass")
        p.stdout.read(2)
        before = self.progress(p)
        self.comes(lambda: self.progress(p) != before)
        p.kill()
        p.wait()
        p = seen("import time\nprint('x', flush=True)\ntime.sleep(300)")
        p.stdout.read(2)
        before = self.progress(p)
        time.sleep(1.5)
        self.assertEqual(self.progress(p), before)

    def comes(self, true):
        import time
        for _ in range(1200):
            if true():
                return
            time.sleep(0.05)
        self.fail("no progress seen")

    def test_a_failed_wait_leaves_nothing_running(self):
        import os, signal
        def drive(p):
            self.await_file("hanging", p)
            os.killpg(p.pid, signal.SIGTERM)
            self.await_file("at", p)  # the uninstall waits for `go`
            self.await_file("never", p, looks=1)
        with self.assertRaisesRegex(AssertionError, "never reached the point"):
            self.interrupted({"FAKE_HANG": "test", "FAKE_SLOW": "uninstall"}, drive)
        self.assertEqual(self.running(), [])
        self.assertEqual(len(self.hung()), 2)  # the brew and its child
        self.assertEqual([x for x in self.hung() if not self.gone(x)], [])
        for pipe in (False, True):
            with self.subTest(pipe=pipe):
                for f in ("hung", "hanging"):
                    (self.fake / f).unlink(missing_ok=True)
                with self.assertRaisesRegex(AssertionError, r"(?s)did not end in 4 s.*its output so far"):
                    self.local(env={"FAKE_HANG": "install"}, pipe=pipe, limit=4, after="hanging")
                self.assertEqual(len(self.hung()), 2)  # the brew and its child: they were there
                self.assertEqual([x for x in self.hung() if not self.gone(x)], [])
                self.assertEqual(self.running(), [])

    def test_output_held_by_a_stray_process_does_not_hang_these_tests(self):
        import os, signal, subprocess, time
        p = subprocess.Popen([sys.executable, "-c", "import subprocess\n"
                              "print(subprocess.Popen(['sleep', '60'], start_new_session=True).pid, flush=True)"],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        stray = int(p.stdout.readline())
        self.addCleanup(os.kill, stray, signal.SIGKILL)
        t0 = time.monotonic()
        self.collected(p, limit=1)
        self.assertLess(time.monotonic() - t0, 30)

    def test_a_child_that_ignores_term_is_killed_and_the_call_returns(self):
        for leader_dies in ("0", "1"):
            with self.subTest(leader_dies=leader_dies):
                (self.fake / "hung").unlink(missing_ok=True)
                r = self.local(env={"FAKE_HANG": "install", "FAKE_STUBBORN": "1", "FAKE_LEADER_DIES": leader_dies,
                                    "LF_BREW_TIMEOUT": "2"}, pipe=True)
                self.assertLess(self.since("hanging"), 30, "the pipe stayed open")
                self.assertNotEqual(r.returncode, 0)
                for pid in (self.fake / "hung").read_text().split():
                    self.assertTrue(self.gone(int(pid)), "still running after the end")

    def test_a_tap_that_appears_meanwhile_is_not_shared(self):
        # A second run (or anyone) makes the tap after the check: the tap
        # folder is made with a plain mkdir, which refuses, and the other
        # run's tap is not untapped, removed or written to.
        r = self.local(env={"FAKE_RACE": "lf-ci/homebrew-local"})
        self.assertNotEqual(r.returncode, 0, self.out(r))
        d = self.tap_dir("lf-ci/local")
        self.assertEqual((d / "Formula" / "lfrg.rb").read_text(), "theirs\n")
        for c in self.made_calls():
            self.assertNotRegex(c, r"^brew (untap|uninstall|install)", c)

        r = self.published(env={"FAKE_RACE": "stillglow-dev/homebrew-tap"})
        self.assertNotEqual(r.returncode, 0, self.out(r))
        self.assertEqual((self.tap_dir("stillglow-dev/tap") / "Formula" / "lfrg.rb").read_text(), "theirs\n")
        for c in self.made_calls():
            self.assertNotRegex(c, r"^brew (untap|uninstall|install)", c)

    def test_an_lfrg_command_of_others_is_refused_and_left_alone(self):
        there = self.fake / "prefix" / "bin" / "lfrg"
        there.parent.mkdir()
        for target in (self.brew, self.d / "nowhere"):  # also a link to nothing
            with self.subTest(target=target.name):
                there.unlink(missing_ok=True)
                there.symlink_to(target)
                r = self.local()
                self.assertEqual(r.returncode, 1, self.out(r))
                self.assertIn("bin/lfrg exists", r.stderr)
                self.assertTrue(there.is_symlink())
                for c in self.made_calls():
                    self.assertNotRegex(c, r"^brew (untap|uninstall|install)", c)

    def test_an_lfrg_still_listed_after_the_uninstall_fails(self):
        r = self.local(env={"FAKE_LEAK": "listed"})
        self.assertEqual(r.returncode, 1, self.out(r))
        self.assertIn("the installed list still names lfrg", r.stderr)

    def test_the_trust_of_the_formula_is_taken_back(self):
        for path in (".homebrew/trust.json", ".config/homebrew/trust.json"):
            for leak in ("", "trust"):
                with self.subTest(path=path, leak=leak):
                    (self.fake / "calls").write_text("")
                    (self.fake / "listn").unlink(missing_ok=True)
                    r = self.local(env={"FAKE_TRUST": path, "FAKE_LEAK": leak})
                    self.assertEqual(r.returncode, 1 if leak else 0, self.out(r))
                    self.assertIn("brew untrust --formula lf-ci/local/lfrg", self.made_calls())
                    if leak:
                        self.assertIn("still names lfrg after brew untrust", r.stderr)

    def test_the_time_limit_of_every_step(self):
        self.shim("python3", f"""#!/bin/sh
case "$2" in */tlimit.py) echo "$3 $(basename "$4") $5" >>"$FAKE/limits" ;; esac
exec {sys.executable} "$@"
""")
        def limits(env):
            (self.fake / "limits").write_text("")
            self.local(env=env)
            return (self.fake / "limits").read_text().splitlines()
        self.assertEqual(limits({}), [
            "300 fakebrew --prefix", "300 fakebrew --repository", "300 fakebrew --version", "300 fakebrew list",
            "900 fakebrew install", "300 fakebrew list", "60 lfrg --version", "600 fakebrew test", "300 fakebrew --prefix",
            "300 fakebrew uninstall", "300 fakebrew untap", "300 fakebrew list"])
        self.assertEqual(limits({"FAKE_FAIL": "test"})[-2:], ["120 fakebrew uninstall", "120 fakebrew untap"])

    def test_a_failing_brew_list_is_an_error_not_absence(self):
        r = self.local(env={"FAKE_FAIL": "list"})
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("brew list failed", r.stderr)
        self.assertNotIn("brew install", (self.fake / "calls").read_text())
        r = self.local(env={"FAKE_FAIL": "list2"})
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("brew list failed", r.stderr)

    def test_a_leftover_is_named(self):
        r = self.local(env={"FAKE_LEAK": "cellar"})
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("Cellar/lfrg", r.stderr)

    def test_the_generator_refusing_stops_before_any_install(self):
        (self.rel / "MANIFEST").write_text(f"lanternfish-release {self.V}\nGENFAIL\n")
        r = self.local()
        self.assertNotEqual(r.returncode, 0, self.out(r))
        self.assertNotIn("brew install", (self.fake / "calls").read_text())

    def test_a_formula_that_points_elsewhere_is_refused_before_any_install(self):
        (self.rel / "MANIFEST").write_text(f"lanternfish-release {self.V}\nGENEXTERNAL\n")
        r = self.local()
        self.assertNotEqual(r.returncode, 0, self.out(r))
        self.assertNotIn("brew install", (self.fake / "calls").read_text())

    def test_a_brew_of_another_prefix_is_refused_before_any_install(self):
        r = self.local(env={"FAKE_PREFIX": "/somewhere/else"})
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("not the Homebrew this script was told to use", r.stderr)
        self.assertNotIn("brew install", (self.fake / "calls").read_text())

    def test_a_tap_at_another_commit_or_dirty_is_refused(self):
        r = self.run_script("local", "--release", str(self.rel), "--tap", str(self.tap),
                            "--tap-commit", "0" * 40, "--version", self.V)
        self.assertNotEqual(r.returncode, 0)
        (self.tap / "scripts" / "extra").write_text("x")
        r = self.local()
        self.assertNotEqual(r.returncode, 0)
        self.assertNotIn("brew install", (self.fake / "calls").read_text())

    def test_a_manifest_of_another_version_is_refused(self):
        (self.rel / "MANIFEST").write_text("lanternfish-release 1.2.3\n")
        self.assertNotEqual(self.local().returncode, 0)

    def test_a_missing_brew_is_refused_and_a_path_brew_is_not_used(self):
        r = self.local(env={"LF_BREW": str(self.d / "nope")})
        self.assertNotEqual(r.returncode, 0)
        self.assertFalse((self.d / "BARE").exists())

    def test_bad_arguments_exit_2(self):
        for args in ([], ["nonsense"], ["local"], ["published", "--version", "x"], ["local", "--release", "/nonexistent"]):
            with self.subTest(args=args):
                self.assertEqual(self.run_script(*args).returncode, 2)

    def test_published_passes_and_checks_the_version(self):
        r = self.published()
        self.assertEqual(r.returncode, 0, self.out(r))
        self.assertIn(f"lfrg {self.V}", r.stdout)
        calls = (self.fake / "calls").read_text()
        self.assertIn("brew install stillglow-dev/tap/lfrg", calls)
        self.assertIn("brew untap stillglow-dev/tap", calls)

    def test_published_failures(self):
        for env in ({"FAKE_BINVERSION": "9.9.9"}, {"FAKE_STABLE": "9.9.9"}, {"FAKE_FAIL": "install"},
                    {"FAKE_FAIL": "test"}, {"FAKE_LEAK": "tap"}, {"FAKE_LEAK": "cellar"}):
            for pipe in (False, True):
                with self.subTest(env=env, pipe=pipe):
                    self.assertNotEqual(self.published(env=env, pipe=pipe).returncode, 0)

class GateDiscovery(unittest.TestCase):
    """scripts/gate.sh runs every file its script-test patterns match
    (test_*.py, test-*.sh, *-test.sh). A script that installs into a
    Homebrew prefix and refuses to run without LF_BREW_THROWAWAY or a hosted
    runner must not be named like one."""

    def patterns(self):
        m = re.search(r"for p in ((?:'[^']+' ?)+); do", (ROOT / "scripts" / "gate.sh").read_text())
        self.assertTrue(m, "gate.sh: no script-test patterns found")
        pats = re.findall(r"'([^']+)'", m.group(1))
        self.assertIn("*-test.sh", pats)
        return pats

    def test_scripts_that_need_the_opt_in_are_not_discovered_as_tests(self):
        import fnmatch
        pats = self.patterns()
        needing = []
        for d in ("eval", "ops", "scripts"):
            for p in (ROOT / d).rglob("*"):
                if p.is_file() and p.suffix in (".sh", ".py") and p.name != "test_release_workflow.py":
                    try:
                        if "LF_BREW_THROWAWAY" in p.read_text():
                            needing.append(p)
                    except UnicodeDecodeError:
                        pass
        self.assertTrue(needing, "no script needs the opt-in?")
        for p in needing:
            for pat in pats:
                self.assertFalse(fnmatch.fnmatch(p.name, pat), f"{p} matches the gate's pattern {pat}")


class MacosBuiltBy(unittest.TestCase):
    """build-darwin.sh records in BUILDINFO whether a hosted runner or a
    maintainer's own machine built the macOS client (the Linux builds are
    pinned-builder builds and say so already). BUILDINFO is not part of the
    repeatable-build comparison (that compares SHA256SUMS)."""

    SCRIPT = ROOT / "ops" / "release" / "build-darwin.sh"

    def built_by(self, env):
        import subprocess
        s = self.SCRIPT.read_text()
        m = re.search(r"(?s)# built_by: begin\n(.*?)# built_by: end\n", s)
        self.assertTrue(m, "no built_by block")
        r = subprocess.run(["bash", "-c", m.group(1) + '\nprintf %s "$BUILT_BY"'], capture_output=True, text=True,
                           env={"PATH": "/usr/bin:/bin", **env})
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout

    def test_hosted_runner_self_hosted_and_local(self):
        hosted = self.built_by({"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
                                "ImageOS": "macos15", "ImageVersion": "20261207.0585.1"})
        self.assertEqual(hosted, "GitHub-hosted runner (macos15, image 20261207.0585.1)")
        self.assertEqual(self.built_by({"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "self-hosted"}),
                         "GitHub Actions on a self-hosted runner, not a hosted one")
        self.assertEqual(self.built_by({}), "a local machine, not a hosted runner")

    def test_nothing_from_the_environment_breaks_the_json(self):
        v = self.built_by({"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
                           "ImageOS": 'x"\\y', "ImageVersion": "1\n2"})
        self.assertRegex(v, r"^[A-Za-z0-9 .,()_-]+$")

    def test_it_is_in_the_buildinfo(self):
        self.assertIn('"built_by": "${BUILT_BY}"', self.SCRIPT.read_text())


class BaseIndexCheck(unittest.TestCase):
    """ops/release/check-base-index.py REF FILE: FILE (the raw bytes of
    `docker buildx imagetools inspect --raw REF`) must hash to REF's
    digest and be an index with linux/amd64 and linux/arm64 images."""

    MT_INDEX = "application/vnd.oci.image.index.v1+json"
    MT_IMAGE = "application/vnd.oci.image.manifest.v1+json"

    def run_check(self, doc, ref_digest=None, raw=None):
        import hashlib, subprocess, tempfile
        b = raw if raw is not None else json.dumps(doc).encode()
        d = ref_digest or "sha256:" + hashlib.sha256(b).hexdigest()
        with tempfile.TemporaryDirectory() as td:
            f = pathlib.Path(td) / "raw.json"
            f.write_bytes(b)
            return subprocess.run([sys.executable, "-I", str(ROOT / "ops/release/check-base-index.py"),
                                   "debian:trixie-slim@" + d, str(f)], capture_output=True, text=True)

    def entry(self, arch, variant=None, os_="linux", mt=None):
        p = {"architecture": arch, "os": os_}
        if variant:
            p["variant"] = variant
        return {"mediaType": mt or self.MT_IMAGE, "digest": "sha256:" + "a" * 64, "size": 1, "platform": p}

    def test_an_index_with_both_passes(self):
        doc = {"schemaVersion": 2, "mediaType": self.MT_INDEX, "manifests": [
            self.entry("amd64"), self.entry("unknown", os_="unknown"), self.entry("arm64", "v8"), self.entry("386")]}
        r = self.run_check(doc)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("linux/amd64", r.stdout)
        self.assertIn("linux/arm64", r.stdout)

    def test_a_docker_manifest_list_passes(self):
        mt = "application/vnd.docker.distribution.manifest.v2+json"
        doc = {"schemaVersion": 2, "mediaType": "application/vnd.docker.distribution.manifest.list.v2+json",
               "manifests": [self.entry("amd64", mt=mt), self.entry("arm64", "v8", mt=mt)]}
        self.assertEqual(self.run_check(doc).returncode, 0)

    def test_a_single_arch_digest_fails(self):
        doc = {"schemaVersion": 2, "mediaType": self.MT_IMAGE, "config": {"digest": "sha256:" + "b" * 64},
               "layers": []}
        r = self.run_check(doc)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("not an index", r.stderr)

    def test_an_index_without_arm64_fails(self):
        doc = {"schemaVersion": 2, "mediaType": self.MT_INDEX, "manifests": [
            self.entry("amd64"), self.entry("arm", "v7"), self.entry("unknown", os_="unknown")]}
        r = self.run_check(doc)
        self.assertEqual(r.returncode, 1)
        self.assertIn("linux/arm64", r.stderr)

    def test_an_index_without_amd64_fails(self):
        doc = {"schemaVersion": 2, "mediaType": self.MT_INDEX, "manifests": [self.entry("arm64", "v8")]}
        r = self.run_check(doc)
        self.assertEqual(r.returncode, 1)
        self.assertIn("linux/amd64", r.stderr)

    def test_an_arm64_entry_of_another_variant_does_not_count(self):
        doc = {"schemaVersion": 2, "mediaType": self.MT_INDEX, "manifests": [
            self.entry("amd64"), self.entry("arm64", "v9")]}
        self.assertEqual(self.run_check(doc).returncode, 1)

    def test_bytes_that_do_not_hash_to_the_digest_fail(self):
        doc = {"schemaVersion": 2, "mediaType": self.MT_INDEX, "manifests": [self.entry("amd64"), self.entry("arm64")]}
        r = self.run_check(doc, ref_digest="sha256:" + "0" * 64)
        self.assertEqual(r.returncode, 1)
        self.assertIn("do not hash", r.stderr)

    def test_a_ref_without_a_digest_fails(self):
        import subprocess
        r = subprocess.run([sys.executable, "-I", str(ROOT / "ops/release/check-base-index.py"),
                            "debian:trixie-slim", "/dev/null"], capture_output=True, text=True)
        self.assertNotEqual(r.returncode, 0)

    def test_the_pinned_ref_is_the_one_checked(self):
        self.assertRegex((ROOT / "ops/release/runtime.digest").read_text().strip(),
                         r"^debian:trixie-slim@sha256:[0-9a-f]{64}$")


if __name__ == "__main__":
    unittest.main()

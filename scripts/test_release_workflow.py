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

import re
import unittest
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

    def test_runs_the_clean_machine_tests(self):
        c = self.jobs.get("install-test", "")
        self.assertIn("ops/install/clean-machine.sh", c)
        self.assertRegex(c, r"needs: assemble")


if __name__ == "__main__":
    unittest.main()

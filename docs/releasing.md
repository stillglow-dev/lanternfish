# Releasing lanternfish

For maintainers. A release is built by a GitHub Actions workflow, signed by hand with the release key on the maintainer's own machine, and published by hand. No step publishes anything by itself: the workflow has no secrets and no write permission, and the local step only writes files and prints the commands to run.

What a release holds, and how users check it, is in the operator guide (§1.1, "The signed MANIFEST" and "The installer").

## The steps

| # | Step | Where | Manual? |
|---|---|---|---|
| 0 | The release key is in `ops/release/allowed_signers` (once, and when it changes) | a commit | yes |
| 1 | Set the version in `Cargo.toml` (`[workspace.package]`) and the same version in `docs/agents/gemini-extension.json` (a test holds the two equal), commit, land on `main` | a commit | yes |
| 1a | The macOS tests have passed on that commit | GitHub Actions or a Mac | yes (nothing checks it for you) |
| 2 | Run the release workflow on that commit | GitHub Actions | started by hand, then automatic |
| 3 | Download its artifact | your machine | yes |
| 4 | `scripts/release-finish.sh`: verify, sign, fill and sign the installer, write the formula | your machine, with the key | yes (the key never leaves your machine) |
| 5 | The clean-machine tests on the signed result | your machine | yes |
| 6 | Publish, with the commands step 4 printed: assets, then the installer, then the formula | GitHub, the site, the tap | yes |

### 0. The release key

`ops/release/allowed_signers` lists the release keys, one or two (a primary and a backup). Today it lists one, the primary; a second may be added later. Each is a line

```
release@lanternfish.io namespaces="lanternfish-release,lanternfish-installer" ssh-ed25519 AAAA...
```

(or `sk-ssh-ed25519@openssh.com` for a hardware key). The key signs two things, each in its own namespace: the `MANIFEST` (`lanternfish-release`) and `install.sh` (`lanternfish-installer`), so one signature can never pass as the other. A key listed for `lanternfish-release` only cannot sign the installer, and `release-finish.sh` refuses it. Until a key is listed, `scripts/release-sign.sh` refuses every key and no release can be signed. Publish the key line out of band as well (release notes, the site), so a user can compare it in two places.

**When a key is taken out.** An installer that is already published stays as it is: its bytes are signed, and it goes on carrying the keys of its own release. `ops/release/retired_installers` lists each published installer that carries a key which `allowed_signers` no longer lists, one line for each installer and key: the version, the SHA-256 of its `install.sh`, `signed` or `carried`, and the key. `signed` says that this key signed the installer; `carried` says that the installer has the key among its release keys and was signed with a key that is still listed. The site's build reads the file beside `allowed_signers`, and refuses to serve an older installer with such a key and no line. For the site's build, `allowed_signers` is taken at the release's tag. The retired list is taken from a named commit of `main` at or after that tag, and only after `git diff v<version> <commit> -- ops/release/allowed_signers` shows nothing: the tag of 0.2.2 does not have the file, which came to `main` after it. Record that commit with the deploy. When a key is taken out later, add its lines in the same commit, with the SHA-256 of the installer as the site and the GitHub release serve it (the two must agree). A line is for that one file and never admits a new installer: a new one is signed with a listed key and carries only listed keys.

### 1. The version

The tag is `v<version>`; the installer and the formula download from `https://github.com/stillglow-dev/lanternfish/releases/download/v<version>/`. The release commit must hold the key of step 0: `install.sh` embeds the keys of the release commit's `allowed_signers`.

### 1a. The macOS tests

Every release needs the macOS tests (`scripts/macos-tests.sh`) to have passed on its exact commit. No script and no job of the release workflow checks this, so check it before step 2. `ci.yml` tries them daily on `main`. To run them now, start them on a branch at the release commit, since `main` may have moved on (`--ref main` does while it has not):

```bash
git push origin <release commit>:refs/heads/<branch>
gh workflow run ci.yml --ref <branch> -f full=false -f macos=true
gh run list --workflow ci.yml --commit <release commit>
```

A green run alone is not the proof: a run of the gate skips the macOS jobs, and a daily run also skips them once they have passed. What counts is each of the four jobs `macos (<part>)` having succeeded on that commit, in one run or in several, with no later run on that commit in which the part failed or was stopped during its tests (`gh run view <run id>` lists the jobs). A macOS job without steps got no Mac and tested nothing; the run then carries the warning "No Mac came". When none comes, run `scripts/macos-tests.sh` on an Apple silicon Mac, from a clean checkout of the commit.

### 2. The workflow

`.github/workflows/release-amd64.yml` (its file name is the one `main` already registered; it builds every target now). Manual only:

```bash
gh workflow run release-amd64.yml --ref main
```

GitHub dispatches a workflow only when a file of that name is on the default branch, and then runs the copy on the branch given.

| Job | Runner | What |
|---|---|---|
| `linux` (amd64) | `ubuntu-24.04` | `scripts/release.sh --platform linux/amd64 --image`: server and static client tarballs, the quick-start archive; the image loaded on the runner only, for the offline container smoke and the unit check; `lfrg --version`; the MANIFEST fragment |
| `linux` (arm64) | `ubuntu-24.04-arm` | the same, natively on arm64 |
| `macos` | `macos-15` (Apple silicon) | `scripts/release.sh --platform darwin/arm64`: the macOS client |
| `assemble-linux` | `ubuntu-24.04` | as soon as both Linux builds are done, without the macOS build: the base-index check, then `release-manifest.sh assemble --partial` and `verify --partial` over the two Linux fragments, into a **PARTIAL** release (below) |
| `assemble` | `ubuntu-24.04` | first `ops/release/check-base-index.py` on the raw bytes of `docker buildx imagetools inspect --raw` of the pinned base (`ops/release/runtime.digest`): they must hash to the pinned digest and be an index with linux/amd64 and linux/arm64 images, the two platforms `install.sh --try` builds for; then `scripts/release-manifest.sh assemble --complete` and `verify --complete` over the three fragments |
| `install-test` | `ubuntu-24.04`, `ubuntu-24.04-arm` | `ops/install/clean-machine.sh` on the PARTIAL release (Linux: the runner's Docker and Debian and Ubuntu containers), with a throwaway key made in the job. It does not wait for the macOS build |
| `install-test-macos` | `macos-15` | the same, the client only, on the complete release |
| `homebrew-test` | `ubuntu-24.04` (x86-64), `ubuntu-24.04-arm`, `macos-15` | `ops/release/homebrew-check.sh local`: the formula made from this run's `MANIFEST` by the tap's generator, installed with the runner's Homebrew, tested, uninstalled (below) |
| `homebrew-published` | the same three | only with the input `published_formula`: the live tap's formula, installed, tested, uninstalled (below) |

The complete release is one artifact, `lanternfish-<version>-unsigned-<commit>`, kept 7 days:

- `release/`: `MANIFEST` and every file it lists (no signature);
- `logs/`.

**A partial release is never a release.** GitHub can have no macOS runner for hours, and the Linux install tests need only the Linux builds, so `assemble-linux` assembles those alone, in a second artifact, `lanternfish-<version>-PARTIAL-linux-only-<commit>`: `release-partial/` (never `release/`), `PARTIAL.txt` and `logs/`. Everything says so: the artifact's name, the directory's name, `release-manifest.sh verify --partial` printing `PARTIAL: no macOS client, not a release`, the job's summary, and the `MANIFEST` itself, which lists a file `PARTIAL-NOT-A-RELEASE.txt`. Plain `verify`, `verify --complete`, `release-sign.sh`, `release-finish.sh` and another `assemble` refuse any directory whose `MANIFEST` lists that file, whatever the directory is called, so a renamed or copied partial cannot be signed or finished. `release-sign.sh` also signs only a complete release (`verify --complete`): never a fragment, a Linux-only `MANIFEST` or a hand-over with image archives. The script is `homebrew-check.sh`, not `*-test.sh`, because `scripts/gate.sh` runs every file with a test name and this one installs into a Homebrew prefix (a test in `test_release_workflow.py` keeps such scripts out of the gate's patterns). `--partial` takes exactly the two Linux builds and the quick-start archive and refuses a macOS file or an image archive; `assemble --complete` and `verify --complete` refuse it. The Homebrew jobs wait for the complete release instead: the tap's generator needs the macOS client's line in the `MANIFEST`.

A release carries no Docker image and no Debian package. `install.sh --try` builds `lanternfish/daemon:<version>` on the user's own Docker engine from the signed server archive (the Debian base pinned by digest, git, ca-certificates and tini from Debian, the release's binaries copied in), so neither an image archive nor the sources of the image's packages is built, kept or published; `verify --complete` refuses a release that lists an image archive. `scripts/release.sh --image-archive` and `scripts/release-image-sources.sh` stay for an offline hand-over only (a site without access to Debian's mirrors, given an image archive and its sources directly; `LF_IMAGE_DIR` in the installer), never for a public release.

Inputs: `reproducible` (build each Linux target twice and require identical `SHA256SUMS`; off by default), `install_tests` (on by default) and `published_formula` (off by default; see "The Homebrew jobs").

#### The Homebrew jobs

`homebrew-test` (after `assemble`, beside `install-test`) and `homebrew-published` run `ops/release/homebrew-check.sh` on a real Homebrew on x86-64 Linux, arm64 Linux and Apple silicon macOS. GitHub's runner images have Homebrew (7.0.x in December 2026): on the Linux images at `/home/linuxbrew/.linuxbrew`, not on `PATH` (the runner-images readme says so and gives the `shellenv` line); on macOS at `/opt/homebrew`. The script installs into the Homebrew prefix itself (its taps and its Cellar), so it refuses to run, with exit 2 and before any `brew` call or write, unless it is a GitHub-hosted runner (`GITHUB_ACTIONS=true` and `RUNNER_ENVIRONMENT=github-hosted`) or `LF_BREW_THROWAWAY=1` says the Homebrew is disposable (a container). It refuses a machine that already has the tap or `lfrg` and leaves those alone; on failure or interrupt it undoes only what this run made, through `brew`, and never removes a tap directory by hand. A `brew list` that fails or times out is an error. The script runs the `brew` at those known places, checks that it reports the prefix it was found under, and never runs a `brew` from `PATH`. Every `brew` command runs with a `HOME`, a cache and a config directory made for the run and removed at the end.

- `local` (the default; job `homebrew-test`): the tap's generator, `scripts/gen-lfrg-formula.py` of `stillglow-dev/homebrew-tap`, is checked out at the commit named by `TAP_COMMIT` at the top of the workflow (a full commit id; it is another repository's code, so it is pinned by hand like `--tap-commit` of `release-finish.sh`, and the script refuses a tap checkout at another commit or with changes). It makes the formula from this run's `MANIFEST` with the base URL `https://127.0.0.1:<port>/v<version>`, where the script serves the release's files over HTTPS with a throwaway certificate that only this `brew` trusts (`HOMEBREW_CURLRC`). The formula goes into a tap of its own, `lf-ci/local`, and is installed by its full name. Then: `lfrg --version` prints `lfrg <version>`, `brew test`, the licence files are in the keg, `brew uninstall`, `brew untap`, and nothing named `lfrg` or `lanternfish` is left under the Homebrew prefix (Homebrew's own lock file for the formula excepted), in the tap directory, in `brew list` or in the trust file. The machine must start without that tap or formula.
- `published` (job `homebrew-published`, input `published_formula`): `brew install stillglow-dev/tap/lfrg` from the live tap, `lfrg --version` equal to the version `brew info` reports for the formula, `brew test`, uninstall, untap, nothing left. No build, assemble or install-test job runs then (they skip), so the live tap can be checked at any time, on x86-64 Linux as well:

  ```bash
  gh workflow run release-amd64.yml --ref main -f published_formula=true
  ```

Both only read: the published mode reads the public tap, and nothing is pushed or signed. A failing command stops the step (the workflow's shell is `bash -eo pipefail`, so the `| tee` keeps the script's status), and `scripts/test_release_workflow.py` checks that nothing in these jobs can hide a failure and runs the script against a fake `brew` that fails, leaves files behind or reports another prefix.

#### When no macOS runner comes

If the `macos` job is still waiting for a runner, the Linux jobs and the Linux install tests run anyway. To finish without it, build the macOS client by hand on an Apple silicon Mac and assemble the complete release yourself from the workflow's Linux fragments (kept 3 days) plus that one. What the tools already enforce: `release.sh` refuses a dirty tree (`--allow-dirty` marks the version `-dirty`), and `release-manifest.sh assemble` refuses inputs that name two commits or two versions, a `-dirty` version, a target given twice and a quick-start archive that differs; `--complete` then refuses a release that lacks any asset. From a clean checkout of the same commit the workflow ran on (`git status` empty):

```bash
git switch --detach <commit the workflow ran on>
scripts/release.sh --platform darwin/arm64            # writes dist/<version>/darwin-arm64
gh run download <run id> -n fragment-linux-amd64 -D ~/frag/linux-amd64
gh run download <run id> -n fragment-linux-arm64 -D ~/frag/linux-arm64
scripts/release-manifest.sh assemble --complete --out ~/release-<version>/release \
  ~/frag/linux-amd64/fragment ~/frag/linux-arm64/fragment dist/<version>/darwin-arm64
scripts/release-manifest.sh verify --complete ~/release-<version>/release
```

Then continue at step 4 with `~/release-<version>` as the artifact directory. `release-finish.sh` checks again that this checkout is the commit every `BUILDINFO` names.

Say plainly what this is: **that macOS client was built on the maintainer's own machine, not on a clean hosted runner.** Its `BUILDINFO-aarch64-apple-darwin.json` says so in a `built_by` line (`GitHub-hosted runner (<image>, image <version>)`, or `a local machine, not a hosted runner`, taken from the build's environment: informational, the builder's own word; the repeatable-build check compares `SHA256SUMS`, which it does not touch). The Linux builds are pinned-builder builds either way. Its toolchain, SDK and environment are whatever that Mac has, nobody else can reproduce its environment, and it was not run through `install-test-macos` or the Homebrew jobs. Run the macOS clean-machine test (step 5) on it before publishing, and note in the release notes that the macOS client was built locally.

### 3. Download

```bash
gh run download <run id> -n lanternfish-<version>-unsigned-<commit> -D ~/release-<version>
```

### 4. Finish: sign, installer, formula

From a clean checkout of the release commit, with a checkout of the Homebrew tap (`stillglow-dev/homebrew-tap`) at a commit whose `scripts/gen-lfrg-formula.py` you have read:

```bash
scripts/release-finish.sh --version <version> --key <path to the release key> \
  --tap <tap checkout> --tap-commit <full commit id of the tap> --out <new directory> ~/release-<version>
```

The generator is another repository's code and runs on the machine that holds the release key, so it is pinned by hand: the tap checkout must be at `--tap-commit` and hold no changed or untracked file. When the tap has moved on, read the generator's diff before naming the new commit.

It refuses, and writes nothing, unless: this checkout's workspace version is `<version>`, its `HEAD` is the commit every `BUILDINFO` names, and it has no changed or untracked file; `release/` verifies as the complete release of `<version>` (every asset of the install contract, each sha256, each `BUILDINFO`, the quick-start archive read, and no image archive listed); the tap checkout is clean and at `--tap-commit`. Then, on a copy: it signs the `MANIFEST` (`scripts/release-sign.sh`) and checks the signature against `allowed_signers`; fills `install.sh` (`scripts/release-installer.sh`) and signs it (`release-sign.sh --installer`); runs the tap's `scripts/gen-lfrg-formula.py` on the signed `MANIFEST`. A `release/` that already holds a `MANIFEST.sig` (signed elsewhere) is checked, not signed again.

The output directory holds `release/` (the GitHub release's files, `MANIFEST.sig` included), `installer/install.sh` and `install.sh.sig`, `tap/Formula/lfrg.rb`, and `PUBLISH.txt`: the publish commands, also printed. Nothing is run: no tag, no upload, no push.

### 5. Clean-machine tests

The workflow's `install-test` jobs (Linux, on the partial release) and `install-test-macos` run these on the unsigned artifacts, with a throwaway key. Run them again here on the signed result, before publishing: it is the first run with the real signature and the real `allowed_signers`.

`ops/install/clean-machine.sh` serves a release over HTTPS on 127.0.0.1 with a throwaway certificate, fills `install.sh` for that address (the published one differs only in the URL), and runs, as the user under test: the installer piped to `sh`, `lfrg --version`, a re-run, `--try` on a fresh git repository with a search for a symbol only it holds (exit 0, its line) and one nobody holds (exit 1), `--try` again, `lanternfish-quickstart destroy --yes`, `--uninstall`, then checks that nothing is left in `HOME`, in `TMPDIR` (where the installer stages its downloads) or in Docker (the image `lanternfish/daemon:<version>`, which uninstall leaves by design, is removed first). `--try` builds that image on the engine under test, so two things stay by design and are named in the output rather than ignored: the Debian base image the installer pins (`LF_BASE_IMAGE` in the `install.sh` served), when the build pulled it, and BuildKit's build cache, with its size from `docker builder du` (without buildx the installer builds with the classic builder, which keeps no cache apart from images, and those are compared). Any other image, container, volume or network that differs fails, and so does a docker listing that does not answer. `HOME` is compared by name and by the content of every file; `.profile`, `.bashrc` and `.zshrc` are made first when it has none, so an edit of a shell start-up file shows. Empty `.local`, `.local/bin`, `.local/share`, `.local/state`, `.config` and `.cache` directories are allowed; nothing else, empty or not.

```bash
ops/install/clean-machine.sh --release <out>/release host            # this machine, a temporary HOME, the client only
ops/install/clean-machine.sh --release <out>/release container debian  # Debian trixie, its own Docker engine, --try
ops/install/clean-machine.sh --release <out>/release container ubuntu  # Ubuntu 24.04
ops/install/clean-machine.sh --release <out>/release container debian --platform linux/amd64  # the other architecture's client, emulated
ops/install/clean-machine.sh --release <out>/release container debian --buildx  # --try builds with buildx (the box has none by default: the classic builder)
```

`host --try` uses the machine's own Docker engine and refuses one that already holds `lanternfish/daemon:<version>` or a quick start, or that cannot say whether it does: it is meant for CI runners. `container` makes its own privileged `docker:dind` engine and removes it, its containers and its volumes at the end; the images it pulls (pinned by digest in the script) stay. With an unsigned artifact, `--throwaway-key` signs a copy of the `MANIFEST` with a key made for the run. The script's own checks run without Docker in `ops/install/clean-machine-test.sh` (part of the gate); the script itself is not part of the gate.

### 6. Publish

Run `PUBLISH.txt` by hand, in its order, stopping at the first failure:

1. **Assets**: the tag `v<version>` on the release commit, pushed; a draft GitHub release from that tag; the files of `release/` uploaded; `install.sh` and `install.sh.sig` attached to the draft too (with immutable releases on, a published release's files are fixed, so everything goes on before it is made public); the release made public; `MANIFEST` and `MANIFEST.sig` downloaded back and compared.
2. **The installer on the site**, only once the assets are public (it downloads them): `install.sh` and `install.sh.sig` copied to the site at `/install/v<version>/` (immutable: never replaced); `/install.sh` pointed at it with a short-cache redirect; the site deployed; the served bytes compared.
3. **The formula**, only once the assets are public (Homebrew downloads them): `Formula/lfrg.rb` copied into the tap, committed and pushed.

Nothing else is published: no image archive, no registry image, no source archive (the release carries no Debian package; `--try` builds the image on the user's engine).

## What is manual

- Listing the release key (step 0) and keeping the private keys (or hardware keys) safe: each under a passphrase, and a backup, when there is one, away from the machine that signs.
- Setting the version and landing the release commit.
- Starting the workflow, and downloading its artifact.
- Signing: `release-finish.sh` runs on the maintainer's machine with the key; the workflow never sees it.
- Every publish command: the tag, the GitHub release and its uploads, the site copy, redirect and deploy, the tap commit and push.
- Comparing the published bytes with the local ones (the commands are printed).
- Reading the tap's generator and naming its commit (`--tap-commit`).

## What has been run, and what has not

**v0.2.0** was published on 2026-12-17 with these steps. The workflow built the Linux files on GitHub, and the macOS client was built on the maintainer's Mac. The maintainer signed the `MANIFEST` and the installer with the release key of that time, which `ops/release/allowed_signers` listed at the tag `v0.2.0` and no longer lists. The clean-machine tests passed on the signed files. The files were published by hand, each compared with the signed one, then the Homebrew formula, and `ops/release/homebrew-check.sh published` passed. On 2026-12-18 the signature and checksum commands of the install page were run on Debian 13 against the published files. 0.1.0 was unsigned. What it did not show is under "Not tested".

**v0.2.1** (published on 2026-12-28) and **v0.2.2** (2026-12-29) are signed with the key that `ops/release/allowed_signers` now lists alone. The installer of v0.2.1 still carries the key that was taken out, and the installer of v0.2.0 was signed with it: both are in `ops/release/retired_installers` (step 0). This section does not yet say which of the steps above were run for these two releases.

### Before v0.2.0

The record from before the first signed release. Where it says a step had not been run, v0.2.0 ran it (the workflow on GitHub, the publish commands, a real release key); "Not tested" is brought up to date.


Run locally before R169, when a release still carried image archives (`--try` then loaded them), on an arm64 Mac, from a throwaway checkout whose `allowed_signers` listed a throwaway key: `scripts/release.sh` for linux/arm64 and linux/amd64 (with image archives) and darwin/arm64; the workflow's assemble steps (`assemble --complete`, `verify --complete`, `release-image-sources.sh collect`); `release-finish.sh` with that key and the tap's real generator; `clean-machine.sh` on the result: Debian and Ubuntu containers with `--try` (arm64, in a nested engine), the same with the amd64 client under emulation (the engine and so the image stayed arm64), and the macOS client in a temporary HOME. Every container run then failed one check, "nothing left in HOME": `lanternfish-quickstart destroy` left two empty directories of its own, `~/.config/lanternfish` and `~/.local/state/lanternfish-quickstart`. `destroy` now removes them when nothing else is in them. After that change, from a linux/arm64 and darwin/arm64 build of this change (a throwaway key for the signature): the Debian and Ubuntu arm64 containers with `--try` passed every check, including nothing left in `HOME`, `TMPDIR` and Docker, and so did the macOS client in a temporary HOME. The amd64 client under emulation was not run again after the change.

Run locally after R169 (the image built by `install.sh --try` from the server archive), on an arm64 0.1.0 release with a throwaway key, in a nested Docker Engine 29: `clean-machine.sh container debian` without buildx (the classic builder) and `container debian --buildx`, both 22/22 to the end (`--buildx`: the build cache and BuildKit's `~/.docker/.token_seed` named, nothing else left). The Docker before-and-after comparison and the HOME allowance also have Docker-free tests (`clean-machine-test.sh`, a fake docker).

Not tested:

- **The workflow has run on GitHub once, for v0.2.0**: the Linux builds and the install tests passed. Before that it was checked with actionlint (with shellcheck) and the repository's static checks (`scripts/test_release_workflow.py`): actions pinned by commit, read-only permissions, no secrets, manual dispatch only, time limits, the runner labels.
- On GitHub's runners: the `macos-15` build (v0.2.0's macOS client was built on a Mac).
- `clean-machine.sh host --try` (meant for runners; it refuses a machine that holds a quick start) and `--try` with an amd64 engine and image.
- A hardware (`sk-ssh-ed25519`) key: not tried.
- The Homebrew jobs on GitHub's runners: nothing has run there. Run locally only: `ops/release/homebrew-check.sh` in the official `homebrew/brew` container on arm64 (native, Homebrew 4.6.20 and, after `brew update`, 7.0.21), `local` and `published`, both passing; and `local` on x86-64 in an emulated container (qemu on an Apple silicon Mac), where Homebrew's own Ruby stopped making progress at `brew install` for over twenty minutes, so it proved nothing. Every `brew` call in the script has a time limit, so a hang like that fails the job instead of holding it. What only GitHub can show: that the runners' Homebrew (not on `PATH` on Linux; its owner and permissions for the `runner` user), `HOMEBREW_CURLRC` and the throwaway certificate work with the `curl` Homebrew uses on `macos-15` (the macOS install runs in Homebrew's sandbox), that the runner's glibc (2.39) adds none of the implicit dependencies the older container had, real x86-64 hardware, and the live tap's formula on each runner.
- The clean-machine tests with `XDG_CONFIG_HOME`, `XDG_STATE_HOME` or `XDG_DATA_HOME` set: every run used the default paths.

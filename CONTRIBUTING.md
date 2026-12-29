# Contributing to lanternfish

Thank you for helping. This page says how to send a change and what it has
to meet. lanternfish is made by stillglow and is licensed under
Apache-2.0 ([LICENSE](LICENSE)).

## Licence

You do not sign a contributor licence agreement and you do not assign your
copyright. You keep it, and license your contribution under Apache-2.0
(section 5: inbound = outbound), the same licence as the rest of the
repository. No sign-off line is required.

Everything here stays Apache-2.0. Code under another licence, or behind a
licence check, is not accepted. Third-party files listed in `NOTICE` keep
their own licences.

## The rules every change must keep

These are lanternfish's hard rules. A change that breaks one is not
accepted, however fast or convenient it is.

1. **Zero false negatives.** An answer is never shorter than what the
   engine found without saying so. A match missed without disclosure is a
   bug, not a trade-off.
2. **A leak is worse than a false negative.** Nothing a principal may not
   read can surface, in any form: not a path, a count, a snippet, or an
   effect on ranking. When the two conflict, hide.
3. **Fail closed.** Unknown, stale or unreadable permission state is
   treated as no access, never as a grant. An error never widens what
   someone can see.
4. **Nothing silently partial.** A result that is not complete says so
   (`complete: false` with a reason). Never drop work quietly.
5. **Repository content is untrusted.** Files, refs, configuration and
   code-host responses are data, never commands. Nothing from a repository
   is executed, and every parser has limits.

The threat model is in
[docs/design/threat-model.md](docs/design/threat-model.md).

## What you need

- **rustup.** The toolchain is pinned in `rust-toolchain.toml`; rustup
  installs it the first time you run cargo in the checkout.
- **git 2.46 or later.** The tests drive git directly (`LANTERNFISH_GIT`
  names a specific binary; otherwise the first `git` on `PATH`). macOS's
  own `/usr/bin/git` is older: `brew install git`. Ubuntu 24.04 ships 2.43: run
  `sudo add-apt-repository ppa:git-core/ppa`, then `sudo apt install git`.
  (`scripts/cloud-setup.sh` also has a kernel.org tarball and a build from a
  pinned tag as fallbacks, but it is for throwaway machines.)
- **ripgrep and GNU grep.** The oracle tests compare the engine with them.
  They look for `/opt/homebrew/bin/rg` and `/opt/homebrew/bin/ggrep` (the
  macOS Homebrew paths: `brew install ripgrep grep`). Anywhere else, set
  `LANTERNFISH_RG` and `LANTERNFISH_GREP` to their paths. On Debian or
  Ubuntu: `sudo apt install ripgrep`, then
  `export LANTERNFISH_RG=/usr/bin/rg LANTERNFISH_GREP=/usr/bin/grep`.
- **cargo-nextest 0.9.152.** `cargo install cargo-nextest --locked
  --version 0.9.152`. The per-crate command below uses it. `scripts/gate.sh`
  uses it when it is there, says so when it is not, and refuses any other version.

`bash scripts/cloud-setup.sh` sets up a throwaway Debian or Ubuntu machine
(it runs `sudo apt-get` and writes to `/opt/homebrew/bin`): do not run it
on your own laptop. On macOS: `brew install git ripgrep grep`.

Tests of file ownership and permissions fail as root. So on Linux as root the
script also creates a user `lanternfish-test` and prints the command that runs
tests as that user; `bash scripts/cloud-setup.sh --test-user` does only that
step.

## The three checks

Every change passes these before it is merged:

```bash
export LANTERNFISH_DATA="$HOME/lanternfish-data"   # any directory outside the repo
fixtures/make_fixtures.sh            # once; writes $LANTERNFISH_DATA/fixtures
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

A maintainer's full gate, which includes these three, takes about 83
minutes on a GitHub runner; no figure is recorded for a laptop. While you
work, `cargo nextest run -p <crate>` (or `cargo test -p <crate>`) tests one
crate. Run the whole set once before you send the change.

The server crate's tests keep read-only fixtures in `target/tmp/cached`, and
`cargo clean` stops at them with "Permission denied". Make them writable first:

```bash
chmod -R u+w target/tmp/cached && cargo clean
```

`scripts/gate.sh --plan` shows which of these a change needs, and what a
maintainer's gate will run for it. The gate itself is described in
[docs/maintainers.md](docs/maintainers.md).

The full gate can run on Linux. The tests whose behaviour depends on macOS
are in `scripts/macos-tests.sh`, which runs on a Mac and as the `macos` job
of `.github/workflows/ci.yml`; `--plan` lists them and what is left out.

A change lands on a review and the full gate, which may run on Linux. The
macOS tests run daily on `main`, and before landing for a change to the
client, the installer or code specific to macOS. Every release needs them to
have passed on its exact commit.

Add tests for what you change. A bug fix comes with a test that failed
before the fix.

## Sending a change

1. Open an issue first for anything larger than a small fix, so the
   approach can be agreed before you write it.
2. Keep a pull request to one change.
3. Say in the description what you tested, and what you did not. Paste
   the end of your `cargo test --workspace` output.

No CI runs on pull requests (on `main` the full gate runs weekly and the
macOS tests daily, both can be started by hand, and a push only runs a short
hygiene check), so no checks will appear on your pull request. That is normal. A maintainer runs the gate on
your change before it is merged.

Security problems are not reported in public issues: see
[SECURITY.md](SECURITY.md).

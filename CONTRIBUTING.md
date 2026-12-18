# Contributing to lanternfish

Thank you for helping. This page says how to send a change and what it has
to meet. lanternfish is made by stillglow and is licensed under
Apache-2.0 ([LICENSE](LICENSE)).

## No contributor licence agreement

You do not sign a contributor licence agreement and you do not assign your
copyright. You keep the copyright in your work and license it under
Apache-2.0, the same licence as the rest of the repository.

## Licence of contributions

Contributions are licensed under Apache-2.0 (section 5: inbound = outbound).
No sign-off line is required.

## The rules every change must keep

These are lanternfish's hard rules. A change that breaks one is not
accepted, however fast or convenient it is.

1. **Zero false negatives.** A search returns every match. One missed
   match is a bug, not a trade-off.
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
  names a specific binary; otherwise the first `git` on `PATH`).
- **ripgrep and GNU grep.** The oracle tests compare the engine with them.
  They look for `/opt/homebrew/bin/rg` and `/opt/homebrew/bin/ggrep` (the
  macOS Homebrew paths: `brew install ripgrep grep`). Anywhere else, set
  `LANTERNFISH_RG` and `LANTERNFISH_GREP` to their paths.
- **cargo-nextest 0.9.152, optional.** `cargo install cargo-nextest --locked
  --version 0.9.152`. `scripts/gate.sh` uses it when it is there and says so
  when it is not.

On a fresh Linux machine, `bash scripts/cloud-setup.sh` installs all of
this: rustup with the pinned toolchain, cargo-nextest, and, as needed, git,
ripgrep and GNU grep, which it links into `/opt/homebrew/bin` so the
defaults above resolve.

## The three checks

Every change passes these before it is merged:

```bash
export LANTERNFISH_DATA="$HOME/lanternfish-data"   # any directory outside the repo
fixtures/make_fixtures.sh            # once; writes $LANTERNFISH_DATA/fixtures
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`scripts/gate.sh --plan` shows which of these a change needs, and what a
maintainer's gate will run for it. The gate itself is described in
[docs/maintainers.md](docs/maintainers.md).

Add tests for what you change. A bug fix comes with a test that failed
before the fix.

## Code under another licence is not accepted

Everything in this repository is and stays Apache-2.0, except the third-party files listed in `NOTICE`; code under another licence, or a feature gated behind a licence check, is not accepted.

## Sending a change

1. Open an issue first for anything larger than a small fix, so the
   approach can be agreed before you write it.
2. Keep a pull request to one change.
3. Say in the description what you tested, and what you did not.

Security problems are not reported in public issues: see
[SECURITY.md](SECURITY.md).

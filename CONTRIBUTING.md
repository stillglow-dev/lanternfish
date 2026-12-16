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

## The three gates

Every change passes these before it is merged, either in full or, through
`scripts/gate.sh`, for the part of the workspace the change can affect:

```bash
export LANTERNFISH_DATA="$HOME/lanternfish-data"   # any directory outside the repo
fixtures/make_fixtures.sh            # once; writes $LANTERNFISH_DATA/fixtures
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`scripts/gate.sh [<commit>]` is how a change is gated on a shared machine.
It checks the commit out in its own worktree with its own build cache,
and only one such run happens at a time, so use it instead of
running the commands side by side.

It runs what the change can affect (D58). A change to a crate runs format,
lint on the whole workspace, and the tests of that crate and of every
crate that depends on it. A change to documents or scripts alone runs the
checks that read them. Anything else, and at least one run a day, is the
full gate: the three commands above, the test files under `ops/`
and `scripts/`, the local-path check and the licence check.
`scripts/gate.sh --plan` says what a commit would run, `--full` asks for
everything, and `--status` shows who holds the gate. It stops with a
reason, and never waits, when the disk is too full.

Four things make it faster (D65):

- **Tests run in parallel** under
  [cargo-nextest](https://nexte.st), with the doctests under `cargo test
  --doc`. Install the pinned version once: `cargo install cargo-nextest
  --locked --version 0.9.152`. Without it the gate runs `cargo test` and
  says so. A test that must not run beside others is named in
  `.config/nextest.toml`; a lock inside a test program does not hold
  across nextest's processes.
- **A slow set**, four seeded fuzz and differential test programs, runs in
  every full gate and in a scoped gate only when the change touches what
  they exercise (the `SLOW` table in the script). The verdict line says
  what was left to the full gate.
- **A stale commit stops at once.** Merge `main` before you queue. If
  `main` moves while your run waits, it prints `GATE STALE` and exits 76
  without building; merge `main` and queue again. `--stale-ok` gates an
  old commit on purpose. Fast-forward `main` as soon as your pass is
  printed: the next run waits up to three minutes for it (D70), so that
  it does not start on a commit your merge is about to make stale.
- **A docs re-check.** If your commit passed and `main` then moved by
  documents only, the gate of the commit that merges `main` in runs the
  documentation scope alone and says `docs re-check of <commit>`.

Add tests for what you change. A bug fix comes with a test that failed
before the fix.

### The Linux tier

On macOS, every mirror is in git's reftable format and the filesystem
folds case. The shipped image runs on Linux, with git's files
ref format, a case-sensitive filesystem and Debian trixie's git.
`scripts/gate-linux.sh [<commit>]` runs the scm and daemon tests of a
commit there, in the release builder that `ops/release/builder.digest`
pins, as an ordinary user, with no network and a time limit on each test
run (R57). It needs Docker. Measured: 7 minutes from a cold cache, with
about 2.5 GB of Docker's disk for its cache, and about 4 GB more for
the builder image and the build's layers; about 9 minutes for a commit
after another, every run rebuilding the workspace's own crates so that
no older commit's binaries are tested (measured once, with other tests
running on the machine). It is not a merge gate. Run it:

- **before a release**, on the commit to be released;
- **when a change touches sync code**: anything under
  `crates/lanternfish-scm/` or `crates/lanternfish-core/`; the daemon's
  `src/sync.rs`, `engine.rs`, `github.rs`, `gitlab.rs`, `ado.rs`,
  `unquarantine.rs`, `preflight.rs`, `run.rs`, `config.rs`,
  `restore.rs`, `visibility.rs` and `perms.rs`, and its `tests/`;
  `ops/release/builder.digest`, `Dockerfile` and `gitconfig`;
  `ops/gate-linux/`, `scripts/gate-linux.sh`, `Cargo.lock` and
  `rust-toolchain.toml`. `scripts/gate.sh --plan` then prints `linux
  tier advised: scripts/gate-linux.sh <commit>`; it changes no verdict.

It tests the commit, never the working tree (`git archive`), and prints
`LINUX PASS` or `LINUX FAIL` with the reason. Exit codes: 0 pass, 1 a
failure, 2 usage or a missing Docker, pin or toolchain, 74 too little
free disk or a disk that filled up. A Docker restart in the middle of a
run (Docker Desktop restarts its VM when a setting such as Rosetta
changes) reads as `LINUX ERROR … docker went away during the run`,
exit 2, not a test failure: run it again; nothing needs clearing
first. `--plan` says what it would run. A
test must not need `kill`, `pkill`, `killall` or anything else the slim
builder lacks: send signals with `libc::kill`, to a process group when
its children must go too (`docs_checks::no_kill_binary_from_path`).

One test was seen to fail on a loaded machine: scm's
`reconcile::tests::sigkill_mid_reconcile_converges` ("the killed children
committed nothing"). R66 gave it more time while nothing has committed;
should a `LINUX FAIL` still name only it, re-run it on a quiet machine,
do not wave it through, and report it. Any other failure beside it
stands.

The tier is advisory (D85): it changes no merge verdict. Whether a
release must wait for a fresh `LINUX PASS` is not decided.

## Code under another licence is not accepted

Everything in this repository is and stays Apache-2.0, except the third-party files listed in `NOTICE`; code under another licence, or a feature gated behind a licence check, is not accepted.

## Sending a change

1. Open an issue first for anything larger than a small fix, so the
   approach can be agreed before you write it.
2. Keep a pull request to one change.
3. Say in the description what you tested, and what you did not.

Security problems are not reported in public issues: see
[SECURITY.md](SECURITY.md).

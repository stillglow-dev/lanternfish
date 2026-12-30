# Maintainers

How changes are gated and released. Contributors do not need this page:
[CONTRIBUTING.md](../CONTRIBUTING.md) has the short path. The release steps
are in [releasing.md](releasing.md).

## The gate

`scripts/gate.sh [<commit>]` is how a change is gated on a shared machine.
It checks the commit out in its own worktree with its own build cache,
and only one such run happens at a time, so use it instead of
running the commands side by side.

It runs what the change can affect. A change to a crate runs format,
lint on the whole workspace, and the tests of that crate and of every
crate that depends on it. A change to documents or scripts alone runs the
checks that read them. Anything else, and at least one run a day, is the
full gate: the three checks of CONTRIBUTING.md (format, lint, tests),
the test files under `ops/` and `scripts/`, the local-path check and the licence check.
`scripts/gate.sh --plan` says what a commit would run, `--full` asks for
everything, and `--status` shows who holds the gate. An option may stand before
the commit or after it; one that the gate does not know, and a second commit, are
refused. It stops with a reason, and never waits, when the disk is too full.

`GATE PASS` needs proof. The plan is sealed with its digest when it is made,
and a plan that does not fit its seal is refused. Every step it demands must
have ended well: with the exit code 0, which the step's own process wrote down as
its last act, and under the eyes of its guard. A step whose process was gone before
that has failed, whatever exit code is left. Tests must have run, in a command that
names every planned crate, and none may be counted as failed; every test program
must have come to its end, so that a test that calls `exit(0)` hides no other;
and every planned script test file must have run exactly once. Anything else is
`GATE FAIL` with the reason. The counts come from the output of the step in
question alone, so what a test prints is never read as the gate's or nextest's
own words. A pass whose verdict cannot be stored, as on a full disk, is
`GATE BLOCKED`. A run that has begun removes the older verdict of its commit, so a
pass never outlasts a later run that failed or was stopped.

A test that finds a tool or a variable missing and returns has passed for
nextest. The gate finds these by what they print (`skipped: ...`, `skip ...`;
the pattern `SKIP` in the script), counts them in the verdict and names each
above it. A test that leaves itself out must therefore say so in these words.
Without cargo-nextest they are not named, and the verdict says that.

No file can take tests out of the run unseen. The step `config` refuses a
setting in `.config/nextest.toml` that it does not know to be harmless (a
default filter, retries, a timeout that passes, wrapper scripts, ...), and a
runner, another target or an alias in cargo's configuration. The gate's output
names what it allows: flags and profiles in cargo's configuration, `test =
false`, `doctest = false` and `harness = false`, test files that are no target,
targets that need a feature, crates outside the workspace, and the toolchain.
To allow another setting, add it to `check_config` in the script.

A file that is named like a test and is not run is refused too, wherever it is:
`test_app.py`, `b_test.sh` or `x-test.bash`, also among a crate's fixtures. Only
`test_*.py`, `test-*.sh` and `*-test.sh` under `eval/`, `ops/` and `scripts/` are
run. Give a fixture another name (`app_sample.py`), or, where a crate's test needs
that very name, let the test write the file to a temporary directory.

A pass is of the commit and of nothing else:

- **The tree.** After the checkout and before the verdict the gate compares its
  worktree with the commit: `HEAD`, the index, and the content and mode of every
  tracked file, which it hashes itself, so that marks in the index
  (`skip-worktree`, `assume-unchanged`), cached times and filters count for
  nothing. A difference is `GATE FAIL` (step `tree`) and names the files. So is a
  file that a step wrote or moved away and put back, with whatever time, a file
  that it made beside the commit's and removed, and a new file that no `.gitignore` of the
  commit names: cargo would build it, or a check read it. A test therefore writes
  to a temporary directory, not to the checkout. What the commit's `.gitignore`
  names may appear, and is gone at the next checkout.
- **The lock file.** Cargo runs with `--locked`: a `Cargo.lock` that does not fit
  the manifests fails.
- **The caller's variables.** Those for cargo, rustc, rustup, nextest, clippy,
  python and git do not reach the run, but for those that say where a tool lives,
  how it reaches the network and who commits. Nor do those that the tests read:
  `LANTERNFISH_BLESS` and its like, by which a test rewrites what it expects,
  and those that change how much a test does. The gate says which of these it was
  given. A name that is none to the shell, whatever is in it
  (`LANTERNFISH_BLESS.x`, `LANTERNFISH_BLESS+x`, one with a space or with a digit
  first), it cannot unset: the gate then starts itself anew without it, and names
  it in a line of its own. When it cannot ask which names these are, it ends with
  2 and runs nothing. A new variable that a test reads begins with `LANTERNFISH_` or `LF_`,
  or is added to `passes_on` in the script; `gate-scripts-test.sh` fails on one
  that would reach the run.
- **What cargo and nextest print.** The gate reads it, for the counts and for
  cargo's word that another build held its lock. So it sets every setting of
  cargo's `[term]` table itself (`quiet`, `verbose`, `color`, `hyperlinks`,
  `unicode`, `progress.when`, `progress.width`, `progress.term-integration`), which
  comes before any configuration file. The step `config` refuses another setting
  in that table, and `term.progress` given as a single word, which no variable
  overrules. nextest reads no configuration of the user's, and no `NEXTEST_*`
  variable of the caller's reaches it.
- **Files above the worktree.** Settings of clippy and rustfmt there, or in the
  home directory, are shut out. Of cargo's configuration outside the commit, the
  step `config` lets through jobs, target directories, linkers and the network,
  switches off `rustc-wrapper`, and refuses what could turn a failure into a pass
  (other flags than the linker's, `[env]`, `rustdoc`, debug assertions, ...). It
  also refuses attributes in the repository's `info/attributes`.
- **The toolchain.** cargo, rustc, clippy, rustfmt and rustdoc are run from the
  directory in which rustup keeps the toolchain that the commit names
  (`$RUSTUP_HOME/toolchains`), not through what stands before them on `PATH` or in
  cargo's home: a script there could leave tests out and give the right version.
  The step `config` refuses any other program of these names, a toolchain that
  rustup does not keep there, and a link to one. cargo-nextest is not part of the
  toolchain; the gate knows it only by the version that it gives.
- **The build cache.** Cargo does not tell two checkouts that share a target
  directory apart. When something other than a gate has built in the gate's, or a
  gate was killed there, or the caller sets something else for the crates in C
  than the run before, every crate is built anew, those of the registry too: what
  was set for builds that no gate vouches for is not known. Cargo goes by the
  times of the files, so the gate sets these itself: a file whose content is that
  of the run before keeps its time, any other gets the time of now. No hook of
  git's runs in the gate's checkout. A build there
  while a gate runs is `GATE FAIL` (`cache`): the gate notes what is in the
  directory after each step, and what it finds before the next must be the same.
  A build that still runs there when a gate comes to clear the directory holds
  cargo's lock: that gate clears nothing, runs nothing and says so in its
  `GATE FAIL`. The files of cargo's locks are never cleared away.
  A test must not build in the gate's target directory either.
- **Cached fixtures.** The server crate's tests build the fixtures they only read
  once, in `target/tmp/cached`, and take the write bits off, so that a test that
  writes to one fails. `cargo clean` and `rm -rf target` stop at the read-only
  directories: run `chmod -R u+w target/tmp/cached` first, when no test runs. The
  gate does so in its own target directory, when it empties `target/tmp` and in
  `--clean`. A fixture not used for seven days goes when another is built.
- **The worktree.** One that cannot be used, as after a run that was killed in
  git (`index.lock`) or a directory without its `.git`, is made anew. Only the
  gate that holds the lock uses it.
- **The clone.** Clones on one machine share the gate's directory, its lock and
  its build cache, but each has a `main` of its own. The worktree is made anew
  for another clone, and a full pass counts as the day's only in its own.

What is allowed but changes what a pass means is named in the verdict:

- `LANTERNFISH_GIT`, `_RG`, `_GREP`, `_ZOEKT_BIN` and the like, `CC`, `CFLAGS` and
  every other variable that the build of the crates in C goes by, also with a
  target in its name and also when it is empty (`CFLAGS_x86_64_unknown_linux_gnu`,
  `LIBSQLITE3_FLAGS`, `PKG_CONFIG_PATH`; `builds_with` in the script), and the
  linker flags, build profiles and crate sources of the machine's cargo
  configuration, and a `scripts/gate.sh` that is not the commit's. Such a pass
  proves nothing later: it is neither the day's full gate nor the ground of a docs
  re-check. So where one of these is always set, every gate is a full one: leave
  it unset, and have the tool where the tests look by themselves.
- Tests that skipped themselves. Such a pass does count, and a docs re-check
  that stands on it says so again.

Each step writes to a file of its own, which the log names and gets when the
step has ended. A step cannot read the terminal. When a step ends, or the gate
is stopped, what the step started is ended too, at any depth: TERM first, KILL
after ten seconds. Nothing else gets a signal. The gate knows a process of the
step by its process group, by a mark in its environment or by its parents, and
looks every two seconds. One that sheds all three between two looks, as a
daemon started with `env -i setsid` can, is not found and goes on running: a
test that starts such a program must end it itself.

Five things make it faster:

- **Tests run in parallel** under
  [cargo-nextest](https://nexte.st), with the doctests under `cargo test
  --doc`. Install the pinned version once: `cargo install cargo-nextest
  --locked --version 0.9.152`. The gate reads that version's output, so with
  any other it stops with `GATE FAIL`. Without any it runs `cargo test` and
  says so. A test that must not run beside others is named in
  `.config/nextest.toml`; a lock inside a test program does not hold
  across nextest's processes.
- **The script test files run side by side**, half as many at once as the
  run has CPUs, but at least two (`LF_GATE_SCRIPT_JOBS` changes it). So a
  script test uses temporary directories, ports and stand-in programs of its
  own, and stops processes by their id, not by name. The log holds each file's
  output whole, in the listed order, and names the files that failed. A file that
  still runs after an hour is stopped and fails the gate. So does a full gate
  that finds no such file, and a file whose path holds a space or any other
  character than letters, digits and `. _ / + -`.
- **A slow set**, four seeded fuzz and differential test programs, runs in
  every full gate and in a scoped gate only when the change touches what
  they exercise (the `SLOW` table in the script). The verdict line says
  what was left to the full gate.
- **A stale commit stops at once.** Merge `main` before you queue. If
  `main` moves while your run waits, it prints `GATE STALE` and exits 76
  without building; merge `main` and queue again. `--stale-ok` gates an
  old commit on purpose. Fast-forward `main` as soon as your pass is
  printed: the next run waits up to three minutes for it, so that
  it does not start on a commit your merge is about to make stale.
- **A docs re-check.** If your commit passed and `main` then moved by
  documents only, the gate of the commit that merges `main` in runs the
  documentation scope alone and says `docs re-check of <commit>`.

A scoped gate follows the crates' dependencies, and the tables `READERS` and
`SCRIPT_READERS` in the script name the tests that read files outside their own
crate. `scripts/test_gate_readers.py` looks for such tests and fails on one that
the plan leaves out: name it there, and in the table.

What it does not see: it reads words, not programs. It finds a path that goes up
from the crate's directory or the current one, also through a variable, a constant
or a function of the same file, `include!` and its like, an argument or a directory
of a program that is started, and `git rev-parse --show-toplevel`. It does not find
a path that comes from a function of another file or crate, that is put together
from parts far from each other, or that a started program finds by itself; nor a
script that is named only by a variable. So a scoped pass says of itself `no
other test ran`, and means the tests that the plan names, no more. What it misses
waits for the day's full gate.

Other limits of the gate:

- A feature that one crate turns on in another is on in a build of the whole
  workspace, and may be off in a scoped run, or the other way round.
- A `build.rs` that reads a file outside its crate and does not say so with
  `cargo:rerun-if-changed` is not run again when only that file changes.
- A script test whose name is not one of the patterns above and does not look like
  a test to the gate, as `foo-tests.sh`, is neither run nor refused.

Add tests for what you change. A bug fix comes with a test that failed
before the fix.

## The Claude Code plugin

`scripts/check-agent-plugin.sh` checks the [agent kit's plugin](agents/README.md)
with the real `claude` program, where the docs check `agent_plugin.rs` only knows
the rules that were copied into it. It does this:

- It runs the official validator on the marketplace and on the plugin, both with
  `--strict`, and prints every warning. The warning that the plugin has no version is let
  through, in both reports, because it has none on purpose (`ALLOWED` in the script); any
  other warning fails. The validator does not know every field: a misspelt `args` passes
  it, and only the connection shows it.
- It adds the working tree as a marketplace, installs the plugin and looks that it is
  listed, enabled and without a load error. It does the same with the `--sparse` line of
  the agent kit's README, where git takes a copy of the working tree in place of GitHub.
- With `--lfrg <path of the built lfrg>`, it looks that `claude mcp list` says the
  plugin's server is connected, through that `lfrg` to a stand-in server on loopback.

It needs no sign-in, asks no model, and gives `claude` a throwaway home and
configuration directory, never yours. A run takes about two minutes, most of it
`claude` trying to reach Anthropic's server, which the script does not let it.

A configuration that an administrator set for the whole machine still applies, and
`claude mcp list` would start its servers. Where the script finds one (the system
directory, a macOS profile, or on WSL the Windows ones, if drive C: is mounted), it leaves the connection out,
says why, and exits with 78.

Exit codes: 0 pass, 1 a failure, 2 usage or no temporary directory, 77 no `claude` on
`PATH`, 78 all passed but the connection, which was left out on a managed machine. The
gate does not run it, only its test with a stand-in `claude`. The job `agent-plugin` in
`.github/workflows/ci.yml` runs it every Sunday, or by hand with the input
`agent_plugin`, and there 77 and 78 are failures too.

The job installs Claude Code 2.1.358 with `npm ci`, from the version and the digests in
`scripts/agent-plugin/package.json` and `package-lock.json`. The package with the program
is named there beside the main one, because npm does not enforce the digest of a package
that is only optional. Node is pinned in the job, and with it npm. No install script runs
by itself; the job runs the one that Claude Code needs, `install.cjs`, by name, and stops
if `claude` is then not the pinned version. To raise the version, run this
in `scripts/agent-plugin/`, change the number here, and run the script with the new
version on `PATH`:

```bash
V=<version>
npm install --package-lock-only --ignore-scripts --save-exact \
  "@anthropic-ai/claude-code@$V" "@anthropic-ai/claude-code-linux-x64@$V"
```

## The Linux tier

On macOS, every mirror is in git's reftable format and the filesystem
folds case. The shipped image runs on Linux, with git's files
ref format, a case-sensitive filesystem and Debian trixie's git.
`scripts/gate-linux.sh [<commit>]` runs the scm and daemon tests of a
commit there, in the release builder that `ops/release/builder.digest`
pins, as an ordinary user, with no network and a time limit on each test
run. It needs Docker. It is not a merge gate. Measured:

- 7 minutes from a cold cache;
- about 9 minutes for a commit after another (measured once, with other
  tests running on the machine). Every run rebuilds the workspace's own
  crates, so that no older commit's binaries are tested;
- about 2.5 GB of Docker's disk for the cache, and about 4 GB more for
  the builder image and the build's layers.

Run it:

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
committed nothing"). The test allows more time while nothing has committed;
should a `LINUX FAIL` still name only it, re-run it on a quiet machine,
do not wave it through, and report it. Any other failure beside it
stands.

The tier is advisory: it changes no merge verdict. Whether a
release must wait for a fresh `LINUX PASS` is not decided.

# The Linux tier (R57): the scm and daemon tests of one commit inside the
# release builder, so that git's files ref format, a case-sensitive
# filesystem and Debian trixie's git are exercised (the merge gate runs on
# a dev machine such as a Mac, where mirrors are reftable and names fold).
#
# Built only through scripts/gate-linux.sh, which exports the commit with
# `git archive`, passes BUILDER from ops/release/builder.digest (the
# release build's pin: the tier and the release cannot drift) and reads
# the verdict from what this writes:
#
#   docker buildx build -f ops/gate-linux/Dockerfile \
#     --build-arg BUILDER="$(cat ops/release/builder.digest)" \
#     --build-arg TOOLCHAIN=<rust-toolchain.toml's channel> \
#     --build-arg RUN_ID=<new for every run> \
#     --output type=local,dest=<out dir> <export of the commit>
#
# The target directory is a cache mount that outlives runs and commits;
# in-container.sh touches every source file first, inside the mount's
# lock, so that no older build's binaries are taken as this commit's.
#
# Output: env.txt (tree id, git, filesystem, uid, case probes), guard.txt and
# tests.txt (the two cargo test runs), status.txt (each step's exit code;
# see ops/gate-linux/in-container.sh). The build succeeds whatever the
# tests do, so that the files can be exported; the script decides.
#
# Network: only `apt-get install git` (the builder's Debian mirror) and
# `cargo fetch --locked` (crates.io, as Cargo.lock pins). The test stage
# runs with --network=none. Nothing is pushed or tagged. No procps: no
# test may need a `kill` binary (TM-G9), and the tier shows it.
#
# No `# syntax=` line: the engine's own Dockerfile frontend is used, so
# nothing but the builder image is pulled.

# No default. Without it the build stops at its first line with
# "base name (${BUILDER}) should not be blank": pass the pin.
ARG BUILDER

FROM ${BUILDER} AS base
# The channel of the commit's rust-toolchain.toml, passed by the script.
# RUSTUP_TOOLCHAIN overrides that file, so that rustup does not try to
# install its components offline; reading it from the file keeps the two
# from drifting.
ARG TOOLCHAIN
RUN test -n "$TOOLCHAIN" \
 || { echo "TOOLCHAIN is not set: pass rust-toolchain.toml's channel" >&2; exit 1; }
ENV RUSTUP_TOOLCHAIN=${TOOLCHAIN}
# git only: trixie ships 2.47, the version the runtime image uses. Not
# pinned to a package version (nor is the runtime image's); the verdict
# line names the version that ran. coreutils (timeout) is in the image.
RUN apt-get update \
 && apt-get install -y --no-install-recommends git \
 && rm -rf /var/lib/apt/lists/*
# Tests run as an ordinary user: permission-based tests mean nothing as root.
RUN useradd -m -u 1000 lf && chown -R lf /usr/local/cargo
USER lf
ENV CARGO_TARGET_DIR=/home/lf/target TMPDIR=/home/lf/tmp \
    LANTERNFISH_GIT=/usr/bin/git HOME=/home/lf \
    CARGO_TERM_COLOR=never LF_EXPECT_CASE_SENSITIVE=1 \
    CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
WORKDIR /home/lf/src

FROM base AS fetched
COPY --chown=lf Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY --chown=lf crates ./crates
# The only networked cargo step.
RUN cargo fetch --locked

FROM fetched AS tested
COPY --chown=lf . ./
# Tests run git inside the source tree: give the export a repository of
# its own (a worktree's .git would be a pointer to a host path; an export
# has none). `-f`: every exported file, ignored or not, so that the
# snapshot's tree id is the tested commit's (env.txt `tree`).
RUN --network=none rm -rf .git \
 && git init -q && git add -A -f \
 && git -c user.name=lf -c user.email=lf@localhost commit -qm snapshot
# Declared after the snapshot so that only the test step depends on them.
# RUN_ID is new for every run: a cached test step would replay an old
# result under a new date. env.txt records it and the script checks it.
ARG RUN_ID
ARG PACKAGES="-p lanternfish-scm -p lanternfish-daemon"
ARG GUARD_TIMEOUT=15m
ARG TESTS_TIMEOUT=60m
ARG CARGO_JOBS=4
# One target cache per architecture (BuildKit sets TARGETARCH: arm64,
# amd64), so that a run on one cannot overwrite the other's. Changing the
# id made the next arm64 run cold and left the old
# `lanternfish-gate-linux-target` mount unused (internal note, not published).
ARG TARGETARCH
RUN --network=none \
    --mount=type=cache,id=lanternfish-gate-linux-target-${TARGETARCH},target=/home/lf/target,uid=1000,sharing=locked \
    RUN_ID="$RUN_ID" PACKAGES="$PACKAGES" GUARD_TIMEOUT="$GUARD_TIMEOUT" \
    TESTS_TIMEOUT="$TESTS_TIMEOUT" CARGO_JOBS="$CARGO_JOBS" \
    sh ops/gate-linux/in-container.sh

FROM scratch AS out
COPY --from=tested /home/lf/out/ /

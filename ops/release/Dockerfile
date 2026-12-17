# syntax=docker/dockerfile:1.7
#
# lanternfish image (design notes, not published). Build from the repo
# root, through scripts/release.sh (which sets the build args below), or:
#
#   docker buildx build -f ops/release/Dockerfile \
#     --build-arg SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
#     --build-arg LANTERNFISH_GIT_COMMIT=$(git rev-parse HEAD) \
#     --build-arg LF_VERSION=0.1.0 --load -t lanternfish/daemon:0.1.0 .
#
# Stages: `build` (pinned Rust builder, locked + offline compile),
# `dist` (the release files only, for `--output type=local`) and the
# default runtime stage (Debian trixie slim, non-root, git >= 2.46).
# Base images are pinned by digest; ops/release/{builder,runtime}.digest
# hold the same references and a test keeps them equal.

ARG BUILDER=rust:1.100.1-slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578
ARG RUNTIME=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# The build stage runs on the engine's own platform: a foreign
# --platform is cross-compiled (Debian's gcc cross toolchain as linker and
# C compiler), never compiled under emulation; only the runtime stage's
# apt runs emulated. A native build is unchanged.
FROM --platform=$BUILDPLATFORM ${BUILDER} AS build
ARG BUILDER
ARG TARGETARCH
ARG BUILDARCH
ARG SOURCE_DATE_EPOCH
ARG LANTERNFISH_GIT_COMMIT
ARG LF_VERSION
ENV RUSTUP_TOOLCHAIN=1.100.1
WORKDIR /src
# Manifests first, so the dependency fetch is cached across source edits.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
# The networked steps: the rust-std of the target platform (gnu, when
# cross) and of its static musl target for lfrg (R127), for the pinned
# toolchain by name; rustup checks each download's sha256 against the
# channel manifest, fetched over TLS (it does not check the manifest's
# signature by default); the C toolchain for them; then the
# crates.io sources, exactly as Cargo.lock pins. musl-tools gives musl-gcc
# for a native musl build; a cross build takes gcc-<arch>-linux-gnu and
# libc6-dev-<debarch>-cross (a Recommends, so named), which
# compiles lfrg's C (ring, blake3) and links both targets.
#
# Those Debian packages link the released binaries, so they are pinned for
# a byte-for-byte rebuild: apt reads only snapshot.debian.org at one fixed
# timestamp (the latest import at or before it, for trixie, trixie-updates
# and trixie-security), after every packaged version in the builder image
# above, so nothing is downgraded; each package build-inner.sh records in
# BUILDINFO.json (build_packages) is named with its exact version as well.
# The base image's other sources are deleted, so the live mirror is never
# read; a snapshot that cannot be reached, after a few retries
# (snapshot.debian.org is rate-limited), or a version that differs fails
# the build. Signatures are still verified against the base image's Debian
# archive keyring (Signed-By); only the Valid-Until expiry is off, for
# these sources alone, because a snapshot's Release files are old by
# design (sources.list(5)). https works with the builder's own
# ca-certificates and apt. To move the pin: a new timestamp, the versions
# it offers, then scripts/release.sh --check-reproducible.
COPY <<EOF /etc/apt/sources.list.d/snapshot.sources
Types: deb
URIs: https://snapshot.debian.org/archive/debian/20261201T000000Z
Suites: trixie trixie-updates
Components: main
Check-Valid-Until: no
Signed-By: /usr/share/keyrings/debian-archive-keyring.pgp

Types: deb
URIs: https://snapshot.debian.org/archive/debian-security/20261201T000000Z
Suites: trixie-security
Components: main
Check-Valid-Until: no
Signed-By: /usr/share/keyrings/debian-archive-keyring.pgp
EOF
RUN set -eu; \
    case "$TARGETARCH" in amd64) t=x86_64 ;; arm64) t=aarch64 ;; *) echo "unsupported $TARGETARCH" >&2; exit 1 ;; esac; \
    rustup target add --toolchain 1.100.1 "$t-unknown-linux-gnu" "$t-unknown-linux-musl"; \
    if [ "$TARGETARCH" = "$BUILDARCH" ]; then \
      pkgs="musl-tools=1.2.5-3.1~deb13u1 musl=1.2.5-3.1~deb13u1 musl-dev=1.2.5-3.1~deb13u1"; \
    else \
      a="$(echo "$t" | tr _ -)"; \
      pkgs="gcc-$a-linux-gnu=4:14.2.0-1 binutils-$a-linux-gnu=2.44-3 libc6-dev-$TARGETARCH-cross=2.41-11cross1"; \
    fi; \
    rm -f /etc/apt/sources.list; \
    find /etc/apt/sources.list.d -mindepth 1 ! -name snapshot.sources -delete; \
    apt-get -o Acquire::Retries=5 --error-on=any update; \
    apt-get -o Acquire::Retries=5 install -y --no-install-recommends $pkgs; \
    rm -rf /var/lib/apt/lists/*
RUN cargo fetch --locked
COPY LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt ./
COPY docs/reference-config.md ./docs/reference-config.md
COPY docs/operator-guide.md ./docs/operator-guide.md
COPY ops/release ./ops/release
COPY ops/quickstart ./ops/quickstart
RUN --network=none LF_BUILDER="${BUILDER}" LF_TARGETARCH="${TARGETARCH}" \
    SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH}" \
    LANTERNFISH_GIT_COMMIT="${LANTERNFISH_GIT_COMMIT}" \
    LF_VERSION="${LF_VERSION}" \
    bash ops/release/build-inner.sh

FROM scratch AS dist
COPY --from=build /out/ /

FROM ${RUNTIME}
ARG SOURCE_DATE_EPOCH
ARG LANTERNFISH_GIT_COMMIT
ARG LF_VERSION
# git (>= 2.46, MIN_GIT: reftable, refs migrate; trixie ships 2.47), CA roots for https
# hosts, tini to reap git grandchildren. Not pinned, on purpose: unlike the
# build stage's snapshot, these come from the live Debian mirror when the
# image is built (by install.sh --try, on the user's own engine), so they
# carry Debian's security updates. No shell tools are added. A git
# below MIN_GIT fails the build. The
# Debian packages' copyright files stay in /usr/share/doc (the image
# redistributes git, tini and the base system); the rest of the docs go.
# This stage and ops/release/runtime.Dockerfile (the image install.sh
# --try builds from the server archive) are held equal by a test.
RUN apt-get update \
 && apt-get install -y --no-install-recommends git ca-certificates tini \
 && git --version | awk '{ split($3, v, "."); ok = (v[1] + 0 > 2 || (v[1] + 0 == 2 && v[2] + 0 >= 46)) } END { if (!ok) { print "lanternfish: git is missing or older than 2.46, the minimum of lanternfish-daemon (MIN_GIT)" > "/dev/stderr"; exit 1 } }' \
 && rm -rf /var/lib/apt/lists/* /usr/share/man /var/cache/apt/* /var/log/apt /var/log/dpkg.log \
 && find /usr/share/doc -mindepth 1 ! -type d ! -name copyright -delete \
 && groupadd --system --gid 10001 lanternfish \
 && useradd --system --uid 10001 --gid 10001 --no-create-home --home-dir /nonexistent \
      --shell /usr/sbin/nologin lanternfish \
 && install -d -o root -g root -m 0755 /etc/lanternfish /run/secrets \
 && install -d -o 10001 -g 10001 -m 0700 /var/lib/lanternfish
COPY --from=build --chmod=0755 /out/lanternfish-daemon /out/lanternfish /usr/local/bin/
COPY --chmod=0644 ops/release/gitconfig /etc/gitconfig
# lanternfish's licence, its NOTICE and the third-party crate licences.
COPY --chmod=0644 LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt /usr/share/licenses/lanternfish/
# LANTERNFISH_GIT: never a PATH lookup. HOME: git stats it; nothing is
# written there (GIT_CONFIG_GLOBAL=/dev/null).
ENV LANTERNFISH_GIT=/usr/bin/git HOME=/tmp TMPDIR=/tmp
USER 10001:10001
VOLUME ["/var/lib/lanternfish"]
EXPOSE 18765 18766
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
  CMD ["/usr/local/bin/lanternfish-daemon", "healthcheck", "--config", "/etc/lanternfish/lanternfish.toml"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/lanternfish-daemon"]
CMD ["run", "--config", "/etc/lanternfish/lanternfish.toml"]
# dev.lanternfish.quickstart-tls: quickstart.sh reads it (docker image
# inspect) to know that this image's `quickstart init` serves TLS with
# its own certificate.
LABEL org.opencontainers.image.title="lanternfish" \
      org.opencontainers.image.description="lanternfish code search daemon" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${LF_VERSION}" \
      org.opencontainers.image.revision="${LANTERNFISH_GIT_COMMIT}" \
      org.opencontainers.image.created="${SOURCE_DATE_EPOCH}" \
      dev.lanternfish.quickstart-tls="1"

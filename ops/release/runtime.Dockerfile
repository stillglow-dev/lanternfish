# The lanternfish image, built from a Linux server archive (design notes,
# not published): the runtime stage of ops/release/Dockerfile, with the
# archive's own files in place of the build stage's.
#
# ops/release/build-inner.sh stamps it with the version, commit and
# source date (the three ARG values below) and puts it in the server
# archive, lanternfish-<version>-<arch>-unknown-linux-gnu.tar.gz, as
# Dockerfile, so the signed MANIFEST covers it. `install.sh --try` builds
# it on the user's own Docker engine, with no --build-arg, from a context
# of the archive's verified files (binaries 0755, the rest 0644: the
# modes the release image's COPY gives them):
#
#   docker build --platform linux/<arch> -t lanternfish/daemon:<version> \
#     lanternfish-<version>-<arch>-unknown-linux-gnu/
#
# does the same by hand from the extracted archive. Nothing is compiled:
# the engine pulls the Debian base below from Docker Hub, by digest (an
# index for linux/amd64 and linux/arm64), and apt installs git,
# ca-certificates and tini from Debian's signed repositories, in the
# versions Debian serves that day. It builds on BuildKit and on the
# classic builder alike: no syntax directive (that would pull a frontend
# image from Docker Hub), no chmod or mount flag, no heredoc.

ARG RUNTIME=debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

FROM ${RUNTIME}
ARG SOURCE_DATE_EPOCH=@SOURCE_DATE_EPOCH@
ARG LANTERNFISH_GIT_COMMIT=@LANTERNFISH_GIT_COMMIT@
ARG LF_VERSION=@LF_VERSION@
# git (>= 2.46, MIN_GIT: reftable, refs migrate; trixie ships 2.47), CA roots for https
# hosts, tini to reap git grandchildren. Not pinned, on purpose: they come
# from the live Debian mirror when this image is built, so they carry
# Debian's security updates. No shell tools are added. A git
# below MIN_GIT fails the build. The
# Debian packages' copyright files stay in /usr/share/doc (the image
# redistributes git, tini and the base system); the rest of the docs go.
# This file and the runtime stage of ops/release/Dockerfile are held
# equal by a test.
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
COPY lanternfish-daemon lanternfish /usr/local/bin/
COPY gitconfig /etc/gitconfig
# lanternfish's licence, its NOTICE and the third-party crate licences.
COPY LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt /usr/share/licenses/lanternfish/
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

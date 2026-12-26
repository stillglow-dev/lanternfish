#!/usr/bin/env bash
# Installs the lfrg Homebrew formula with a real Homebrew, checks it, and
# removes it again, checking that nothing of ours is left. Run by the
# release workflow's homebrew jobs (.github/workflows/release-amd64.yml)
# on GitHub's runners; nothing is published.
#
#   homebrew-check.sh local --release DIR --tap DIR --tap-commit SHA --version X.Y.Z
#   homebrew-check.sh published
#
# local      DIR is a release (MANIFEST and the client archives, signed or
#            not); TAP is a checkout of the Homebrew tap's repository at
#            SHA (40 hex), clean, whose scripts/gen-lfrg-formula.py is the
#            generator the release maintainer's local step uses. The
#            formula is made from that MANIFEST with the generator,
#            pointing at the archives served over HTTPS on 127.0.0.1 (a
#            throwaway certificate, trusted through HOMEBREW_CURLRC together with the
#            system's roots),
#            put into a tap of its own (lf-ci/local), and installed from
#            there by its full name.
# published  installs the formula the live tap serves,
#            `brew install stillglow-dev/tap/lfrg`, and checks that
#            `lfrg --version` is the version `brew info` reports.
#
# Both then: `lfrg --version` is `lfrg <version>`, `brew test lfrg` passes,
# the keg holds the licence files, `brew uninstall`, `brew untap`, and
# nothing named lfrg or lanternfish is left under the Homebrew prefix, in
# the tap directory, in the installed list or in the trust file.
#
# Which brew: the one at /home/linuxbrew/.linuxbrew/bin/brew (GitHub's
# Linux images have it, off PATH), /opt/homebrew/bin/brew (Apple silicon
# macOS images) or /usr/local/bin/brew. A brew on PATH is never used.
# LF_BREW (a brew to run) with LF_BREW_PREFIX (the prefix it must report)
# is for this script's own tests. Every brew command runs with a HOME, a
# cache and a config directory made for the run and removed at the end.
#
# It installs into the Homebrew prefix itself, so it refuses (exit 2, before
# any brew call or write) unless this is a GitHub-hosted runner or
# LF_BREW_THROWAWAY=1 says the Homebrew is disposable (a container). It
# refuses a machine that already has the tap or lfrg and touches nothing of
# those; on failure or interrupt it undoes only what this run made, through
# brew, and never removes a tap directory by hand.
#
# Exit 0 passed, 1 a check failed, 2 wrong usage.
set -euo pipefail
export LC_ALL=C
umask 077

die2() { echo "homebrew-check.sh: $*" >&2; exit 2; }
die() { echo "homebrew-check.sh: FAIL: $*" >&2; exit 1; }
say() { echo "homebrew-check.sh: $*"; }

MODE="${1:-}"
[[ "$MODE" == local || "$MODE" == published ]] || die2 "usage: homebrew-check.sh local --release DIR --tap DIR --tap-commit SHA --version X.Y.Z | published"
shift
REL="" TAP="" TAPC="" V=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --release|--tap|--tap-commit|--version)
      [[ "$MODE" == local ]] || die2 "$1 is for the local mode"
      [[ $# -ge 2 ]] || die2 "$1 needs a value"
      case "$1" in
        --release) REL="$2" ;;
        --tap) TAP="$2" ;;
        --tap-commit) TAPC="$2" ;;
        --version) V="$2" ;;
      esac
      shift ;;
    *) die2 "unknown argument $1" ;;
  esac
  shift
done
if [[ "$MODE" == local ]]; then
  [[ -n "$REL" && -d "$REL" ]] || die2 "--release needs a release directory"
  [[ -n "$TAP" && -f "$TAP/scripts/gen-lfrg-formula.py" ]] || die2 "--tap needs a checkout holding scripts/gen-lfrg-formula.py"
  [[ "$TAPC" =~ ^[0-9a-f]{40}$ ]] || die2 "--tap-commit needs a full commit id (40 hex)"
  [[ "$V" =~ ^(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})$ ]] || die2 "--version needs X.Y.Z"
fi

# --- only where a Homebrew is thrown away ---------------------------------------------------
# The install goes into the Homebrew prefix itself (its taps, its Cellar), so
# this runs only on a GitHub-hosted runner, or where the caller says the
# Homebrew is disposable (a container): LF_BREW_THROWAWAY=1. Nothing has been
# run or written before this point.
if [[ ! ( "${GITHUB_ACTIONS:-}" == true && "${RUNNER_ENVIRONMENT:-}" == github-hosted ) && "${LF_BREW_THROWAWAY:-}" != 1 ]]; then
  die2 "refusing to run: this is not a GitHub-hosted runner (GITHUB_ACTIONS=true, RUNNER_ENVIRONMENT=github-hosted) and LF_BREW_THROWAWAY=1 is not set; the install goes into the Homebrew prefix itself"
fi

# --- which brew ------------------------------------------------------------------------
BREW="" EXPECT_PREFIX=""
if [[ -n "${LF_BREW:-}" ]]; then
  BREW="$LF_BREW" EXPECT_PREFIX="${LF_BREW_PREFIX:-}"
  [[ -n "$EXPECT_PREFIX" ]] || die "LF_BREW needs LF_BREW_PREFIX"
else
  for c in /home/linuxbrew/.linuxbrew/bin/brew /opt/homebrew/bin/brew /usr/local/bin/brew; do
    if [[ -x "$c" ]]; then BREW="$c" EXPECT_PREFIX="$(dirname "$(dirname "$c")")"; break; fi
  done
fi
[[ -n "$BREW" && -f "$BREW" && -x "$BREW" ]] || die "no Homebrew at a known place (a brew on PATH is not used)"

# --- the run's own HOME, cache and config; the env cleared of HOMEBREW_* ---------------------
while read -r v; do unset "$v"; done < <(compgen -e | awk '/^HOMEBREW_|^XDG_/')
W="" TAPDIR="" INSTALLED=0 TAP_MADE=0 TAPNAME="" SRV_PID="" LIM_PID="" HELD="" STOPPING=0
# INSTALLED and TAP_MADE are set only after this run has made the thing (a
# tap or a keg that was there before is refused, never touched), and cleared
# when it has been removed. Cleanup undoes only those, through brew; a tap
# directory is never removed by hand.
#
# TERM, INT and HUP end the run at any moment. What makes that hold:
# - bash puts a trap off while a foreground child runs, but not in `wait`: so
#   every brew runs in the background and is waited for, and its output goes
#   to a file, not through $(...).
# - cleanup first stops the background children (LIM_PID, SRV_PID), and sends
#   USR1 again until they are gone. Not TERM: a caller may have it ignored, and
#   so the children too. It does not ask `jobs`: after a trap in `wait`, bash
#   can go on listing a child that is gone.
# - from its first line cleanup ignores further signals, and so does the brew
#   it runs: what was made is undone once, within the time limits. That brew
#   runs in the foreground: a signal still pending makes `wait` return at once,
#   and the next step would run beside it.
# - a directory or a background child is made and noted as ours with the
#   signals held (hold, release).
# Not covered: bash 5.2 (not 3.2) can send INT to itself for ever when an INT
# comes in the microseconds in which it starts to wait for a foreground
# command, ignored or not (wait_for in its jobs.c). Seen only with an INT every
# millisecond.
stays() { # WHAT BREW-ARGS: for cleanup, whose rc it sets
  [[ "$rc" != 0 ]] || rc=1
  echo "homebrew-check.sh: $1, and it is not removed by hand; remove it with: $BREW $2" >&2
}
cleanup() { # EXIT-CODE
  trap '' INT TERM HUP PIPE  # PIPE: nobody may be left to read what it says
  trap - EXIT
  STOPPING=1
  local rc="$1" pid n
  for pid in $LIM_PID $SRV_PID; do
    # The helper needs a little over 5 s at most; KILL after 60 s is only so
    # that this ends whatever happens.
    n=0
    while [[ "$n" -lt 600 ]] && kill -s USR1 "$pid" 2>/dev/null; do
      n=$((n + 1)); sleep 0.1
    done
    if [[ "$n" == 600 ]]; then kill -s KILL "$pid" 2>/dev/null || :; fi
  done
  if [[ "$INSTALLED" == 1 ]]; then
    hb 120 uninstall --force lfrg >/dev/null 2>&1 || :
    if [[ -e "$PREFIX/Cellar/lfrg" ]]; then
      stays "lfrg is still at $PREFIX/Cellar/lfrg: brew would not uninstall it" "uninstall --force lfrg" || :
    fi
  fi
  if [[ "$TAP_MADE" == 1 && -d "$TAPDIR" ]]; then
    hb 120 untap "$TAPNAME" >/dev/null 2>&1 ||
      stays "the tap $TAPNAME is still at $TAPDIR: brew would not untap it" "untap $TAPNAME" || :
  fi
  [[ -z "$W" ]] || rm -rf "$W" || :
  exit "$rc"
}
hold() {
  trap 'HELD=130' INT
  trap 'HELD=143' TERM HUP
}
release() {
  trap 'cleanup 130' INT
  trap 'cleanup 143' TERM HUP
  if [[ -n "$HELD" ]]; then cleanup "$HELD"; fi
}
trap 'cleanup $?' EXIT
hold
W="$(trap '' INT TERM HUP; mktemp -d "${TMPDIR:-/tmp}/lf-brew.XXXXXX")" || die2 "cannot make a temporary directory"
release
mkdir -p "$W/home" "$W/cache"
# limited SECONDS COMMAND...: the command, with a time limit (LF_BREW_TIMEOUT
# replaces every limit, for the tests). A hang kills it and its children
# (their process group) and fails: it must not eat the job. python3, because
# macOS has no timeout(1). hb SECONDS ARGS...: the brew, the same way.
cat >"$W/tlimit.py" <<'PY'
import os, signal, subprocess, sys, time
got = []  # the exit status, once this has to stop the child
# The handlers only take a note. A signal that is ignored on entry (in the
# script's cleanup, or by its caller) stays ignored, here and in the child:
# with a handler here the child would start with the signal's default, and
# one to the group would kill it before it has a session of its own. The
# script's own USR1 always counts. The handlers are set before the child is
# started: nobody else would stop it.
for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGUSR1):
    if s == signal.SIGUSR1 or signal.getsignal(s) != signal.SIG_IGN:
        signal.signal(s, lambda num, frame: got.append(128 + num))

def wait(secs):
    try:
        return p.wait(timeout=secs)
    except subprocess.TimeoutExpired:
        return None

def signal_group(sig):
    try:
        os.killpg(p.pid, sig)
    except (ProcessLookupError, PermissionError):
        pass

end = time.monotonic() + float(sys.argv[1])
p = subprocess.Popen(sys.argv[2:], start_new_session=True)
rc = None
while rc is None and not got:
    rc = wait(0.2)
    if rc is None and time.monotonic() > end:
        got.append(124)
if not got:
    sys.exit(rc)
# TERM, a short grace for the leader, then KILL to the whole group whether or
# not the leader is still there: a child that ignores TERM or outlives its
# parent holds the pipe open.
signal_group(signal.SIGTERM)
wait(5)
signal_group(signal.SIGKILL)
p.wait()
if got[0] == 124:  # said last: the reader may be gone, and the write fail
    try:
        os.write(2, ("homebrew-check.sh: TIMEOUT: %s ran over %s s; killed\n" % (sys.argv[3], sys.argv[1])).encode())
    except OSError:
        pass
sys.exit(got[0])
PY
limited() {
  local s="${LF_BREW_TIMEOUT:-$1}" rc=0
  shift
  # A plain `return` in a trap gives the status from before the trap.
  if [[ "$STOPPING" == 1 ]]; then python3 -I "$W/tlimit.py" "$s" "$@"; return $?; fi
  hold
  python3 -I "$W/tlimit.py" "$s" "$@" &
  LIM_PID=$!
  release
  wait "$LIM_PID" || rc=$?
  LIM_PID=""
  return "$rc"
}
hb() { local s="$1"; shift; limited "$s" "$BREW" "$@"; }
export HOME="$W/home" XDG_CONFIG_HOME="$W/home/.config" XDG_CACHE_HOME="$W/home/.cache"
export HOMEBREW_CACHE="$W/cache" HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ANALYTICS=1 \
  HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_INSTALL_CLEANUP=1 HOMEBREW_NO_EMOJI=1
unset GIT_DIR GIT_WORK_TREE GIT_CONFIG_GLOBAL

hb 300 --prefix >"$W/out" || die "$BREW --prefix failed"
PREFIX="$(cat "$W/out")"
[[ "$PREFIX" == "$EXPECT_PREFIX" ]] || die "$BREW reports the prefix $PREFIX, not $EXPECT_PREFIX: not the Homebrew this script was told to use"
hb 300 --repository >"$W/out" || die "$BREW --repository failed"
REPO="$(cat "$W/out")"
hb 300 --version
say "brew $BREW, prefix $PREFIX, HOME $HOME (made for this run)"

if [[ "$MODE" == local ]]; then
  TAPNAME=lf-ci/local FULL=lf-ci/local/lfrg TAPDIR="$REPO/Library/Taps/lf-ci/homebrew-local"
else
  TAPNAME=stillglow-dev/tap FULL=stillglow-dev/tap/lfrg TAPDIR="$REPO/Library/Taps/stillglow-dev/homebrew-tap"
fi

# --- a machine that holds none of ours -------------------------------------------------------
[[ ! -e "$TAPDIR" ]] || die "the tap $TAPNAME is already on this machine ($TAPDIR): not a clean runner"
hb 300 list --formula >"$W/out" || die "brew list failed (or timed out): cannot tell whether lfrg is installed"
if grep -qx lfrg "$W/out"; then die "lfrg is already installed: not a clean runner"; fi
[[ ! -e "$PREFIX/bin/lfrg" && ! -L "$PREFIX/bin/lfrg" ]] || die "$PREFIX/bin/lfrg exists: not a clean runner"

# --- local: the formula from this release's MANIFEST -----------------------------------------
if [[ "$MODE" == local ]]; then
  head="$(head -1 "$REL/MANIFEST")" || die "no MANIFEST in $REL"
  [[ "$head" == "lanternfish-release $V" ]] || die "the MANIFEST names ${head#lanternfish-release }, not $V"
  [[ "$(git -C "$TAP" rev-parse HEAD)" == "$TAPC" ]] || die "the tap checkout is not at $TAPC"
  [[ -z "$(git -C "$TAP" status --porcelain --untracked-files=normal)" ]] || die "the tap checkout has changed or untracked files"
  say "generator: tap commit $TAPC"
  mkdir -p "$W/www/v$V" "$W/ca"
  cp -R "$REL"/. "$W/www/v$V/"
  # Key and certificate in two commands: macOS's LibreSSL makes a key from
  # `req -newkey ec -pkeyopt ...` that OpenSSL 3 servers (Python's ssl)
  # cannot use (the handshake fails with a decode error).
  openssl ecparam -name prime256v1 -genkey -noout -out "$W/ca/key.pem" >/dev/null 2>&1 || die "openssl could not make a key"
  openssl req -x509 -new -key "$W/ca/key.pem" -out "$W/ca/cert.pem" -days 2 -subj /CN=127.0.0.1 \
    -addext "subjectAltName=IP:127.0.0.1" >/dev/null 2>&1 || die "openssl could not make a certificate"
  # The trust file brew's curl is given (HOMEBREW_CURLRC) holds the system's
  # public roots and the throwaway certificate. A curl built on OpenSSL (the
  # one Homebrew installs on macOS) trusts only the file it is given and has no
  # certificate folder to fall back on there, so the throwaway certificate
  # alone would cut brew off from formulae.brew.sh. Checking is never turned
  # off. LF_SYSTEM_CA_FILES (space-separated paths) replaces the places looked
  # at, for this script's own tests.
  SYS_CA=""
  for c in ${LF_SYSTEM_CA_FILES:-/etc/ssl/cert.pem /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt}; do
    if [[ -s "$c" ]] && grep -q 'BEGIN CERTIFICATE' "$c"; then SYS_CA="$c"; break; fi
  done
  [[ -n "$SYS_CA" ]] || die "no file of the system's public root certificates found (macOS /etc/ssl/cert.pem, Debian and Ubuntu /etc/ssl/certs/ca-certificates.crt, Fedora /etc/pki/tls/certs/ca-bundle.crt): not going on with the throwaway certificate alone"
  { cat "$SYS_CA"; echo; cat "$W/ca/cert.pem"; } >"$W/ca/trust.pem" || die "cannot make the trust file"
  say "trust file: the roots of $SYS_CA and the throwaway certificate"
  cat >"$W/server.py" <<'PY'
import functools, http.server, os, signal, socketserver, ssl, sys
signal.signal(signal.SIGUSR1, lambda *a: os._exit(0))  # bash reports a child that a signal ended
root, cert, key, port, portfile, limit = sys.argv[1:7]
# The loop that accepts connections waits for no client: one that says
# nothing would block every other. The handshake is made in the connection's
# own thread, and a client that keeps the server waiting for LIMIT seconds, for
# the handshake, for more of its request or to read the answer, is dropped.
# These threads are daemons and do not keep the process alive.
class H(http.server.SimpleHTTPRequestHandler):
    timeout = float(limit)
    def setup(self):
        self.request.settimeout(self.timeout)
        self.request.do_handshake()
        super().setup()
    def log_message(self, *a):
        pass
    def list_directory(self, path):
        self.send_error(404)
# http.server looks up the name of its address, which can take longer than the
# wait for the port. No name is used here.
class Server(http.server.ThreadingHTTPServer):
    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]
srv = Server(("127.0.0.1", int(port)), functools.partial(H, directory=root))
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(cert, key)
srv.socket = ctx.wrap_socket(srv.socket, server_side=True, do_handshake_on_connect=False)
with open(portfile, "w") as f:
    f.write("%d\n" % srv.server_address[1])
srv.serve_forever()
PY
  hold
  python3 -I "$W/server.py" "$W/www" "$W/ca/cert.pem" "$W/ca/key.pem" 0 "$W/port" 30 2>"$W/server.log" &
  SRV_PID=$!
  release
  for _ in $(seq 1 100); do
    [[ ! -s "$W/port" ]] && kill -0 "$SRV_PID" 2>/dev/null || break # it has ended: nothing to wait for
    sleep 0.1
  done
  [[ -s "$W/port" ]] || { cat "$W/server.log" >&2; die "the local HTTPS server did not start"; }
  PORT="$(cat "$W/port")"
  printf 'cacert = "%s"\n' "$W/ca/trust.pem" >"$W/curlrc"
  export HOMEBREW_CURLRC="$W/curlrc"
  BASE="https://127.0.0.1:$PORT/v$V"
  python3 -I "$TAP/scripts/gen-lfrg-formula.py" --manifest "$W/www/v$V/MANIFEST" --version "$V" \
    --base-url "$BASE" --out "$W/lfrg.rb" || die "the generator refused the MANIFEST"
  echo "--- the formula (made by the tap's generator from this release's MANIFEST)"
  cat "$W/lfrg.rb"
  echo "---"
  n="$(grep -cE '^[[:space:]]*url "' "$W/lfrg.rb")" || die "the formula has no url line"
  other="$(grep -E '^[[:space:]]*url "' "$W/lfrg.rb" | grep -vcF "url \"$BASE/")" || other=0
  [[ "$n" -ge 3 && "$other" == 0 ]] || die "the formula's url lines do not all point at $BASE/ ($n lines, $other elsewhere)"
  # Plain mkdir: it refuses when the folder is there, so a second run at the
  # same time (or anyone's tap) is never shared, written to or untapped.
  hold
  if (trap '' INT TERM HUP; mkdir -p "$(dirname "$TAPDIR")" && mkdir "$TAPDIR"); then TAP_MADE=1; fi
  release
  [[ "$TAP_MADE" == 1 ]] || die "cannot make the tap folder $TAPDIR (made meanwhile by someone else?): left alone"
  mkdir "$TAPDIR/Formula"
  cp "$W/lfrg.rb" "$TAPDIR/Formula/lfrg.rb"
  git -C "$TAPDIR" init -q
  git -C "$TAPDIR" add Formula/lfrg.rb
  git -C "$TAPDIR" -c user.name=lf-ci -c user.email=lf-ci@invalid commit -q -m "lfrg $V"
  say "tap $TAPNAME at $TAPDIR"
fi

# --- install, run, test ------------------------------------------------------------------------
if [[ "$MODE" == published ]]; then
  # brew install makes the tap. A tap that someone else makes between this
  # look and brew's own is taken for ours and untapped: brew does not say who
  # made it. This runs only where the Homebrew is thrown away.
  [[ ! -e "$TAPDIR" ]] || die "the tap $TAPNAME was made meanwhile by someone else: left alone"
  TAP_MADE=1
fi
INSTALLED=1
hb 900 install "$FULL"
hb 300 list --versions lfrg >"$W/out" || die "brew list --versions failed"
[[ "$(cat "$W/out")" == lfrg\ * ]] || die "brew does not list lfrg after the install"
if [[ "$MODE" == published ]]; then
  hb 300 info --json=v2 "$FULL" >"$W/out" || die "brew info failed"
  V="$(python3 -I -c 'import json,sys; print(json.load(sys.stdin)["formulae"][0]["versions"]["stable"])' <"$W/out")" ||
    die "brew info gave no version"
  [[ "$V" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "brew info's version is not X.Y.Z: $V"
  say "the published formula is version $V"
fi
limited 60 "$PREFIX/bin/lfrg" --version >"$W/out" || die "lfrg --version failed"
got="$(cat "$W/out")"
echo "$got"
[[ "$got" == "lfrg $V" ]] || die "lfrg --version printed '$got', not 'lfrg $V'"
hb 600 test "$FULL"
hb 300 --prefix lfrg >"$W/out"
KEG="$(cat "$W/out")"
for f in bin/lfrg LICENSE NOTICE THIRD-PARTY-LICENSES.md THIRD-PARTY-LICENSE-TEXTS.txt; do
  [[ -e "$KEG/$f" ]] || die "the keg $KEG has no $f"
done
say "installed and tested"

# --- remove, and look for what is left -----------------------------------------------------------
hb 300 uninstall lfrg
INSTALLED=0
hb 300 untap "$TAPNAME"
TAP_MADE=0
trust=""
for f in "$HOME/.homebrew/trust.json" "$XDG_CONFIG_HOME/homebrew/trust.json"; do
  if [[ -f "$f" ]] && grep -q 'lfrg\|lf-ci' "$f"; then trust="$f"; fi
done
if [[ -n "$trust" ]]; then
  hb 300 untrust --formula "$FULL"
  if grep -q 'lfrg\|lf-ci' "$trust"; then die "the trust file $trust still names lfrg after brew untrust"; fi
fi
left=""
hb 300 list --formula >"$W/out" || die "brew list failed (or timed out): cannot tell whether lfrg is gone"
if grep -qx lfrg "$W/out"; then left="$left
the installed list still names lfrg"; fi
[[ ! -e "$TAPDIR" ]] || left="$left
$TAPDIR"
# Homebrew's own lock file for the formula (var/homebrew/locks/lfrg.formula.lock)
# stays after every uninstall, of any formula: it is not counted.
found="$(find "$PREFIX" -xdev -not -path '*/var/homebrew/locks/*' \( -iname '*lfrg*' -o -iname '*lanternfish*' \) -print)" || die "find under $PREFIX failed"
[[ -z "$found" ]] || left="$left
$found"
if [[ -n "$left" ]]; then
  echo "homebrew-check.sh: FAIL: left behind after uninstall and untap:$left" >&2
  exit 1
fi
say "PASS ($MODE, lfrg $V): installed, run, tested, uninstalled, untapped; nothing of ours is left under $PREFIX"

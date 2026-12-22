#!/usr/bin/env bash
# Tests of the test-user step of scripts/cloud-setup.sh (--test-user). No root,
# network or real account is needed: uname, id, useradd, getent, runuser, the
# Rust tools and the user's git are stand-ins, and it all runs in a throwaway
# directory.
set -uo pipefail

# Under a git hook GIT_DIR is set.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)

HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
trap 'rm -rf "$TMP"' EXIT
TMP="$(cd "$TMP" && pwd -P)"
FAILS=0

stub() { # stub <name>, body on stdin
  { echo '#!/usr/bin/env bash'; cat; } >"$TMP/bin/$1"
  chmod +x "$TMP/bin/$1"
}
mkdir -p "$TMP/bin" "$TMP/sysroot/1.0.0-test/bin" "$TMP/repo/scripts" "$TMP/repo/fixtures"
stub uname <<'EOS'
echo "${FAKE_OS:-Linux}"
EOS
stub id <<'EOS'
if [ $# -eq 1 ]; then echo "${FAKE_UID:-0}"; else [ -e "$T/made" ] && echo 4242; fi
EOS
stub useradd <<'EOS'
echo useradd >>"$T/useradd.log"
[ -z "${FAIL_USERADD:-}" ] || exit 1
mkdir -p "$T/home" && touch "$T/made"
EOS
stub getent <<'EOS'
echo "lanternfish-test:x:4242:4242::$T/home:/bin/bash"
EOS
stub runuser <<'EOS'
shift 3 # -u <user> --
case "$*" in *"test -r "*) [ -z "${FAIL_READ:-}" ] || exit 1 ;; esac
exec "$@"
EOS
stub rustc <<'EOS'
echo "$T/sysroot/1.0.0-test"
EOS
printf '#!/bin/sh\necho "rustc 1.0.0-test"\n' >"$TMP/sysroot/1.0.0-test/bin/rustc"
chmod +x "$TMP/sysroot/1.0.0-test/bin/rustc"
stub rustup <<'EOS'
exit 0
EOS
# The copy of rustup made for the user is what "cargo" runs there.
stub cargo <<'EOS'
exit 0
EOS
stub cargo-nextest <<'EOS'
exit 0
EOS
mkdir -p "$TMP/git/bin"
printf '#!/bin/sh\necho "git version 2.56.1"\n' >"$TMP/git/bin/git"
chmod +x "$TMP/git/bin/git"
# No clone leaves this machine: the build of the user's git fails here.
export REAL_GIT="$(command -v git)"
stub git <<'EOS'
[ "${1:-}" != clone ] || exit 1
exec "$REAL_GIT" "$@"
EOS
cp "$HERE/cloud-setup.sh" "$TMP/repo/scripts/"
echo '[workspace]' >"$TMP/repo/Cargo.toml"
echo 'echo made >>"$T/fixtures.log"' >"$TMP/repo/fixtures/make_fixtures.sh"
git -C "$TMP/repo" init -q

run() { # run [VAR=value ...]: the step's output, then its exit code
  (cd "$TMP/repo" && env -u SSL_CERT_FILE -u CARGO_HTTP_CAINFO -u GIT_SSL_CAINFO -u CURL_CA_BUNDLE \
    T="$TMP" PATH="$TMP/bin:$PATH" GIT_CONFIG_NOSYSTEM=1 LF_TEST_GIT_PREFIX="$TMP/git" "$@" \
    bash scripts/cloud-setup.sh --test-user 2>&1; echo "exit $?")
}
reset() { rm -rf "$TMP/home" "$TMP/made" "$TMP"/*.log; }
has() { # name, output, fixed string it must hold
  if grep -qF -- "$3" <<<"$2"; then echo "ok   $1"; else
    echo "FAIL $1: no '$3' in:"; printf '%s\n' "$2" | sed 's/^/    /'; FAILS=$((FAILS + 1)); fi
}
lacks() { # name, output, fixed string it must not hold
  if grep -qF -- "$3" <<<"$2"; then
    echo "FAIL $1: '$3' in:"; printf '%s\n' "$2" | sed 's/^/    /'; FAILS=$((FAILS + 1))
  else echo "ok   $1"; fi
}
is() { # name, wanted, got
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: '$3', wanted '$2'"; FAILS=$((FAILS + 1)); fi
}
lines() { if [ -f "$TMP/$1" ]; then wc -l <"$TMP/$1" | tr -d ' '; else echo 0; fi; }

for case in "FAKE_UID=1000" "FAKE_OS=Darwin"; do
  reset
  out="$(run "$case")"
  is "$case: does nothing" "exit 0" "$out"
  is "$case: makes no user" 0 "$(lines useradd.log)"
done

reset
out="$(run)"
has "root: exits 0" "$out" "exit 0"
has "root: command runs as the user" "$out" "runuser -u lanternfish-test -- env "
for v in CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 "HOME=$TMP/home" "CARGO_TARGET_DIR=$TMP/home/target"; do
  has "root: command sets $v" "$out" "$v"
done
lacks "root: no warning" "$out" WARNING
has "root: command names the user's git" "$out" "LANTERNFISH_GIT=$TMP/git/bin/git"
is "root: toolchain copied" "rustc 1.0.0-test" "$("$TMP/home/.rustup/toolchains/1.0.0-test/bin/rustc" 2>&1)"
is "root: fixtures made" 1 "$(lines fixtures.log)"
out="$(run)"
has "again: exits 0" "$out" "exit 0"
lacks "again: no warning" "$out" WARNING
is "again: one useradd" 1 "$(lines useradd.log)"
is "again: checkout named safe once" 1 "$(grep -c 'directory = ' "$TMP/home/.gitconfig")"

reset
printf 'ca\n' >"$TMP/ca.pem"
out="$(run SSL_CERT_FILE="$TMP/ca.pem")"
has "CA bundle: the user's copy is named" "$out" "SSL_CERT_FILE=$TMP/home/.config/lanternfish-test/SSL_CERT_FILE.crt"

reset
out="$(run LF_TEST_GIT_PREFIX="$TMP/nogit")"
has "no git build: warns" "$out" "could not be fetched, verified or built"
has "no git build: still prints the command" "$out" "runuser -u"
lacks "no git build: names no git" "$out" "LANTERNFISH_GIT="

for case in FAIL_USERADD=1 FAIL_READ=1; do
  reset
  out="$(run "$case")"
  has "$case: warns" "$out" "WARNING:"
  has "$case: says what will fail" "$out" "fail as root"
  lacks "$case: prints no command" "$out" "runuser -u"
done

[ "$FAILS" -eq 0 ] || { echo "cloud-setup-test: $FAILS failed"; exit 1; }
echo "cloud-setup-test: all passed"

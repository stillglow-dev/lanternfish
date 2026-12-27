#!/usr/bin/env bash
# Tests of scripts/cloud-setup.sh, mostly its test-user step (--test-user). No
# root, network or real account is needed: uname, id, useradd, getent, runuser,
# apt-get, make, the Rust tools and git's clone are stand-ins, and it all runs
# in a throwaway directory.
set -uo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went

# Under a git hook GIT_DIR is set.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars 2>/dev/null)

HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
trap 'rm -rf "$TMP"' EXIT
TMP="$(cd "$TMP" && pwd -P)"
FAILS=0
PIN="$(sed -n 's/^TEST_GIT_COMMIT=\([0-9a-f]*\).*/\1/p' "$HERE/cloud-setup.sh")"
PREFIX="$TMP/git-2.56.1"

# Stand-ins know the throwaway directory as $T without an environment variable:
# the test user's commands start from an empty environment.
stub() { # stub <name>, body on stdin
  { echo '#!/usr/bin/env bash'; echo "T='$TMP'"; cat; } >"$TMP/bin/$1"
  chmod +x "$TMP/bin/$1"
}
mkdir -p "$TMP/bin" "$TMP/sysroot/1.0.0-test/bin" "$TMP/repo/scripts" "$TMP/repo/fixtures" \
  "$TMP/roothome/bin" "$TMP/tools.ok"

# A write under the user's HOME that did not go through runuser is recorded.
for t in mkdir rm tar cp mv ln chmod install tee; do
  real="$(command -v "$t")"
  stub "$t" <<EOS
[ -n "\${AS_USER:-}" ] || case " \$* " in *" \$T/home"*) echo "$t \$*" >>"\$T/root-writes.log" ;; esac
exec "$real" "\$@"
EOS
done
stub uname <<'EOS'
echo "${FAKE_OS:-Linux}"
EOS
stub id <<'EOS'
if [ $# -eq 1 ]; then echo "${FAKE_UID:-0}"; else [ -e "$T/made" ] && echo "${FAKE_USER_UID:-4242}"; fi
EOS
stub useradd <<'EOS'
export AS_USER=1 # it makes the HOME, as the real one does
echo useradd >>"$T/useradd.log"
[ -z "${FAIL_USERADD:-}" ] || exit 1
mkdir -p "$T/home" && touch "$T/made"
EOS
stub getent <<'EOS'
echo "lanternfish-test:x:4242:4242::$T/home:/bin/bash"
EOS
stub runuser <<'EOS'
shift 3 # -u <user> --
env >>"$T/user-env.log"
case "$*" in *"test -r "*) [ ! -e "$T/fail-read" ] || exit 1 ;; esac
export AS_USER=1
exec "$@"
EOS
stub rustc <<'EOS'
echo "$T/sysroot/1.0.0-test"
EOS
printf '#!/bin/sh\necho "rustc 1.0.0-test"\n' >"$TMP/sysroot/1.0.0-test/bin/rustc"
chmod +x "$TMP/sysroot/1.0.0-test/bin/rustc"
# The copy of rustup made for the user is what "cargo" runs there.
stub rustup <<'EOS'
echo "${AS_USER:+user: }rustup $*" >>"$T/rustup.log"
EOS
stub cargo <<'EOS'
echo "cargo $*" >>"$T/cargo.log"
EOS
stub cargo-nextest <<'EOS'
exit 0
EOS
stub nproc <<'EOS'
echo 1
EOS
stub apt-get <<'EOS'
echo "apt-get $*" >>"$T/apt.log"
EOS
# For the full run, which links what it finds: a Mac's grep is not GNU's.
stub rg <<'EOS'
echo "ripgrep 1.0"
EOS
real="$(command -v grep)"
stub grep <<EOS
[ "\${1:-}" != --version ] || { echo "grep (GNU grep) 1.0"; exit; }
exec "$real" "\$@"
EOS
# No clone leaves this machine: an empty directory, at the commit FAKE_COMMIT.
export REAL_GIT="$(command -v git)"
stub git <<EOS
case "\${1:-}" in
  clone) [ -z "\${FAIL_CLONE:-}" ] || exit 1; mkdir -p "\${@: -1}"; exit ;;
  --version) echo "git version 2.56.1"; exit ;;
esac
if [ "\${1:-}" = -C ] && [ "\${3:-} \${4:-}" = "rev-parse v2.56.1^{commit}" ]; then
  echo "\${FAKE_COMMIT:-$PIN}"; exit
fi
exec "$REAL_GIT" "\$@"
EOS
# "make install" writes bin/git first, as git's does; FAIL_INSTALL stops there.
stub make <<'EOS'
echo "make $*" >>"$T/make.log"
for a in "$@"; do case "$a" in prefix=*) prefix="${a#prefix=}" ;; esac; done
[ "${!#}" = install ] || exit 0
mkdir -p "$prefix/bin"
printf '#!/bin/sh\necho "git version 2.56.1"\n' >"$prefix/bin/git"
chmod +x "$prefix/bin/git"
[ -z "${FAIL_INSTALL:-}" ] || exit 1
mkdir -p "$prefix/libexec" && echo helper >"$prefix/libexec/helper"
EOS
printf '#!/bin/sh\necho "ripgrep 1.0"\n' >"$TMP/tools.ok/rg"
printf '#!/bin/sh\necho "grep (GNU grep) 1.0"\n' >"$TMP/tools.ok/ggrep"
chmod +x "$TMP/tools.ok/rg" "$TMP/tools.ok/ggrep"
cp "$HERE/cloud-setup.sh" "$HERE/gate.sh" "$TMP/repo/scripts/"
echo '[workspace]' >"$TMP/repo/Cargo.toml"
echo "echo made >>'$TMP/fixtures.log'" >"$TMP/repo/fixtures/make_fixtures.sh"
git -C "$TMP/repo" init -q

# HOME is one of its own, beside the stand-ins: the step leaves what lies below
# HOME out of the user's PATH, and the caller's may be above $TMP, or unset.
SCRIPT_ARGS=--test-user
run() { # run [VAR=value ...]: the step's output, then its exit code
  (cd "$TMP/repo" && env -u SSL_CERT_FILE -u CARGO_HTTP_CAINFO -u GIT_SSL_CAINFO -u CURL_CA_BUNDLE \
    -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u NO_PROXY -u http_proxy -u https_proxy -u all_proxy -u no_proxy \
    HOME="$TMP/roothome" PATH="$TMP/bin:$PATH" GIT_CONFIG_NOSYSTEM=1 LF_TEST_GIT_PREFIX="$PREFIX" LF_TEST_TOOL_DIR="$TMP/tools" "$@" \
    bash scripts/cloud-setup.sh $SCRIPT_ARGS 2>&1; echo "exit $?")
}
reset() {
  rm -rf "$TMP/home" "$TMP/made" "$TMP/fail-read" "$TMP"/*.log "$PREFIX" "$TMP/tools"
  cp -R "$TMP/tools.ok" "$TMP/tools"
}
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
there() { if [ -e "$1" ]; then echo yes; else echo no; fi; }

reset
for case in "FAKE_UID=1000" "FAKE_OS=Darwin"; do
  reset
  out="$(run "$case")"
  is "$case: does nothing" "exit 0" "$out"
  is "$case: makes no user" 0 "$(lines useradd.log)"
done

reset
out="$(run)"
has "root: exits 0" "$out" "exit 0"
has "root: says it makes the user" "$out" "creating the user lanternfish-test"
has "root: command starts from an empty environment" "$out" "&& env -i "
has "root: command runs as the user" "$out" "runuser -u lanternfish-test -- cargo "
for v in CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 "HOME=$TMP/home" "CARGO_TARGET_DIR=$TMP/home/target"; do
  has "root: command sets $v" "$out" "$v"
done
lacks "root: no warning" "$out" WARNING
has "root: command names the user's git" "$out" "LANTERNFISH_GIT=$PREFIX/bin/git"
is "root: git built and installed" yes "$(there "$PREFIX/libexec/helper")"
is "root: toolchain copied" "rustc 1.0.0-test" "$("$TMP/home/.rustup/toolchains/1.0.0-test/bin/rustc" 2>&1)"
is "root: the copy is the user's default toolchain, for a directory that pins none" 1 \
  "$(grep -cx 'user: rustup default 1.0.0-test' "$TMP/rustup.log" 2>/dev/null)"
is "root: fixtures made" 1 "$(lines fixtures.log)"
is "root: nothing written into the user's HOME as root" "" "$(cat "$TMP/root-writes.log" 2>/dev/null)"
made="$(lines make.log)"
out="$(run)"
has "again: exits 0" "$out" "exit 0"
lacks "again: no warning" "$out" WARNING
lacks "again: says nothing of making a user" "$out" "creating the user"
is "again: one useradd" 1 "$(lines useradd.log)"
is "again: git not built again" "$made" "$(lines make.log)"
is "again: checkout named safe once" 1 "$(grep -c 'directory = ' "$TMP/home/.gitconfig")"

# A link a test run left where root's files go is replaced, not written through.
echo victim >"$TMP/victim"
rm -f "$TMP/home/.cargo/bin/rustup" && ln -s "$TMP/victim" "$TMP/home/.cargo/bin/rustup"
out="$(run)"
is "link in HOME: its target is untouched" victim "$(cat "$TMP/victim")"
is "link in HOME: replaced by a file" no "$(if [ -L "$TMP/home/.cargo/bin/rustup" ]; then echo yes; else echo no; fi)"

# Root's secrets stay with root, both in the setup and in the printed command.
reset
secrets=(GH_TOKEN=s3cret-gh AWS_SECRET_ACCESS_KEY=s3cret-aws GIT_CONFIG_COUNT=1
  GIT_CONFIG_KEY_0=user.name GIT_CONFIG_VALUE_0=s3cret-git)
out="$(run "${secrets[@]}" HTTPS_PROXY=http://me:s3cret-proxy@proxy.invalid:1 no_proxy=localhost.invalid)"
seen="$(cat "$TMP/user-env.log")"
lacks "environment: no secret reaches the user" "$seen" "s3cret-gh"
lacks "environment: no cloud key reaches the user" "$seen" "s3cret-aws"
lacks "environment: no git configuration reaches the user" "$seen" "GIT_CONFIG_VALUE_0"
has "environment: the proxy reaches the user" "$seen" "HTTPS_PROXY=http://me:s3cret-proxy@proxy.invalid:1"
has "environment: no_proxy reaches the user" "$seen" "no_proxy=localhost.invalid"
lacks "environment: the proxy's value is not printed" "$out" "s3cret-proxy"
command_line="$(grep -F 'cargo nextest run' <<<"$out")"
rm -f "$TMP/user-env.log"
(env "${secrets[@]}" PATH="$TMP/bin:$PATH" HTTPS_PROXY=http://proxy.invalid:2 no_proxy=x bash -c "$command_line")
seen="$(cat "$TMP/user-env.log" 2>/dev/null)"
has "printed command: the proxy reaches the user" "$seen" "HTTPS_PROXY=http://proxy.invalid:2"
lacks "printed command: no secret reaches the user" "$seen" "s3cret"

reset
out="$(run HOME="$TMP/roothome" PATH="$TMP/roothome/bin:$TMP/bin:$PATH")"
has "root's HOME: command printed" "$out" "runuser -u"
lacks "root's HOME: not on the user's PATH" "$out" "roothome"

reset
printf 'ca\n' >"$TMP/ca.pem"
out="$(run SSL_CERT_FILE="$TMP/ca.pem")"
has "CA bundle: the user's copy is named" "$out" "SSL_CERT_FILE=$TMP/home/.config/lanternfish-test/SSL_CERT_FILE.crt"

reset
out="$(run FAKE_COMMIT=0000000000000000000000000000000000000000)"
has "wrong commit: warns" "$out" "could not be fetched, verified or built"
is "wrong commit: nothing from the clone runs" 0 "$(lines make.log)"
is "wrong commit: nothing installed" no "$(there "$PREFIX")"
lacks "wrong commit: names no git" "$out" "LANTERNFISH_GIT="

# The stamp says the script made the directory, and at which commit a whole
# install was; the git there says its version. Either one wrong: built again.
made_git() { # made_git <stamp> <version>
  reset
  mkdir -p "$PREFIX/bin"
  echo "$1" >"$PREFIX/.lanternfish-complete"
  printf '#!/bin/sh\necho "git version %s"\n' "$2" >"$PREFIX/bin/git"
  chmod +x "$PREFIX/bin/git"
}
made_git incomplete 2.56.1
out="$(run)"
is "unfinished install: installed again" yes "$(there "$PREFIX/libexec/helper")"
lacks "unfinished install: no warning" "$out" WARNING
made_git "$PIN" 2.40.0
out="$(run)"
is "another version there: installed again" yes "$(there "$PREFIX/libexec/helper")"
lacks "another version there: no warning" "$out" WARNING

# Without the stamp the directory is not the script's to delete.
reset
mkdir -p "$PREFIX/bin" && echo keep >"$PREFIX/file"
printf '#!/bin/sh\necho "git version 2.56.1"\n' >"$PREFIX/bin/git"
chmod +x "$PREFIX/bin/git"
out="$(run)"
has "no stamp: warns" "$out" "WARNING: $PREFIX"
is "no stamp: left alone" keep "$(cat "$PREFIX/file" 2>/dev/null)"
is "no stamp: nothing built" 0 "$(lines make.log)"
lacks "no stamp: names no git" "$out" "LANTERNFISH_GIT="

reset
mkdir -p "$PREFIX"
out="$(run)"
is "an empty directory there: installed" yes "$(there "$PREFIX/libexec/helper")"

reset
out="$(run FAIL_INSTALL=1)"
has "failed install: warns" "$out" "could not be fetched, verified or built"
is "failed install: removed" no "$(there "$PREFIX")"
lacks "failed install: names no git" "$out" "LANTERNFISH_GIT="
out="$(run)"
is "after a failed install: installed" yes "$(there "$PREFIX/libexec/helper")"
has "after a failed install: names the git" "$out" "LANTERNFISH_GIT=$PREFIX/bin/git"

reset
mkdir -p "$TMP/other" && echo keep >"$TMP/other/file"
out="$(run LF_TEST_GIT_PREFIX="$TMP/other")"
has "a prefix not made for this git: warns" "$out" "WARNING:"
is "a prefix not made for this git: left alone" keep "$(cat "$TMP/other/file" 2>/dev/null)"
echo "$PIN" >"$TMP/other/.lanternfish-complete"
out="$(run LF_TEST_GIT_PREFIX="$TMP/other")"
is "a stamped prefix of another name: left alone" keep "$(cat "$TMP/other/file" 2>/dev/null)"

reset
out="$(run FAIL_CLONE=1)"
has "no git build: warns" "$out" "could not be fetched, verified or built"
has "no git build: still prints the command" "$out" "runuser -u"
lacks "no git build: names no git" "$out" "LANTERNFISH_GIT="

for t in rg ggrep; do
  reset
  rm "$TMP/tools/$t"
  has "no $t: warns" "$(run)" "WARNING: $TMP/tools/$t"
  reset
  chmod 644 "$TMP/tools/$t"
  has "$t the user cannot run: warns" "$(run)" "WARNING: $TMP/tools/$t"
done
reset
printf '#!/bin/sh\necho "grep (BSD grep) 1.0"\n' >"$TMP/tools/ggrep"
has "ggrep that is not GNU grep: warns" "$(run)" "WARNING: $TMP/tools/ggrep"

reset
out="$(run FAKE_USER_UID=0)"
has "the user is root: warns" "$out" "is root"
lacks "the user is root: prints no command" "$out" "runuser -u"

for case in FAIL_USERADD FAIL_READ; do
  reset
  if [ "$case" = FAIL_READ ]; then touch "$TMP/fail-read"; out="$(run)"; else out="$(run "$case=1")"; fi
  has "$case: warns" "$out" "WARNING:"
  has "$case: says what will fail" "$out" "fail as root"
  lacks "$case: prints no command" "$out" "runuser -u"
done

reset
SCRIPT_ARGS=""
out="$(run)"
has "full run: exits 0" "$out" "exit 0"
has "full run: ends in the test-user step" "$out" "runuser -u lanternfish-test -- cargo "
lacks "full run: no warning" "$out" WARNING

# Every program of the caller's but ssh-keygen, which the gate's script tests need.
mkdir "$TMP/no-ssh"
while IFS= read -r d; do
  [ -z "$d" ] || ln -s "$d"/* "$TMP/no-ssh/" 2>/dev/null
done < <(printf '%s\n' "$PATH" | tr ':' '\n')
rm -f "$TMP/no-ssh/ssh-keygen"
reset
out="$(run PATH="$TMP/bin:$TMP/no-ssh")"
has "no ssh-keygen: exits 0" "$out" "exit 0"
has "no ssh-keygen: installed" "$(cat "$TMP/apt.log" 2>/dev/null)" "install -y -qq openssh-client"
stub ssh-keygen </dev/null
reset
out="$(run PATH="$TMP/bin:$TMP/no-ssh")"
lacks "ssh-keygen is there: not installed again" "$(cat "$TMP/apt.log" 2>/dev/null)" "openssh-client"

# Without cargo-nextest the setup installs the version the gate pins.
reset
pin="$(sed -n 's/^NEXTEST_PIN=//p' "$HERE/gate.sh")"
mv "$TMP/bin/cargo-nextest" "$TMP/cargo-nextest.stub"
no_nextest=""
while IFS= read -r d; do
  [ -x "$d/cargo-nextest" ] || no_nextest="$no_nextest:$d"
done < <(printf '%s\n' "$PATH" | tr ':' '\n')
out="$(run PATH="$TMP/bin$no_nextest")"
has "no cargo-nextest: exits 0" "$out" "exit 0"
is "no cargo-nextest: installs the gate's pinned version" \
  "cargo install --locked --force cargo-nextest --version $pin" "$(grep -F 'cargo install' "$TMP/cargo.log")"

# Another version is replaced, the pinned one is not.
nextest_says() { # VERSION
  printf '#!/bin/bash\necho "cargo-nextest %s (x 2026-01-01)"\n' "$1" >"$TMP/bin/cargo-nextest"
  chmod 755 "$TMP/bin/cargo-nextest"
}
reset
nextest_says "${pin}1"
out="$(run)"
is "another cargo-nextest: the pinned version is installed in its place" \
  "cargo install --locked --force cargo-nextest --version $pin" "$(grep -F 'cargo install' "$TMP/cargo.log")"
reset
nextest_says "$pin"
out="$(run)"
lacks "the pinned cargo-nextest: not installed again" "$(cat "$TMP/cargo.log" 2>/dev/null)" "cargo install"
mv "$TMP/cargo-nextest.stub" "$TMP/bin/cargo-nextest"

[ "$FAILS" -eq 0 ] || { echo "cloud-setup-test: $FAILS failed"; exit 1; }
echo "cloud-setup-test: all passed"

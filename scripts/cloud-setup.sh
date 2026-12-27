#!/usr/bin/env bash
# Tool setup for a fresh Linux box or CI runner (git >= 2.46, rg, GNU grep).
# Idempotent: safe to run more than once.
# On Linux as root it also prepares a user to run the tests (see below).
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

have() { command -v "$1" >/dev/null 2>&1; }
warn() { echo "cloud-setup: WARNING: $*" >&2; }

# --- Running the tests on Linux as root ---------------------------------------
# Tests of file ownership and permissions fail as root, which may open and
# write anything. So on Linux as root the setup prepares an unprivileged user
# with its own HOME, a copy of the pinned toolchain and its own target/, and
# prints the command that runs tests as that user. The checkout stays root's;
# the user only reads it. Everything in the user's HOME is written by the user,
# so root never follows a link that a test run left there.
# The user also gets a git of its own: the parsers of line history are written
# against git 2.56.1's output, some tests use a cat-file format older releases
# lack, and some need git grep's Perl regexes (PCRE2). The system git stays.
# Tests with this git do not cover the older versions the project supports
# (2.46 and later).
# The user's commands start from an empty environment: root's holds tokens.
# `cloud-setup.sh --test-user` does only this step.
TEST_USER=lanternfish-test
TEST_HOME=""
TEST_GIT_VER=2.56.1
TEST_GIT_COMMIT=03b41523c576f26ad34085378717a0c1b287470f # v2.56.1^{commit}
TEST_GIT_PREFIX="${LF_TEST_GIT_PREFIX:-/usr/local/lib/lanternfish-test/git-$TEST_GIT_VER}"
# Where the tests look for rg and GNU grep.
TOOL_DIR="${LF_TEST_TOOL_DIR:-/opt/homebrew/bin}"
as_user() { env -i HOME="$TEST_HOME" PATH="$PATH" runuser -u "$TEST_USER" -- "$@"; }
no_user() { warn "$*; no test user prepared, and tests of file ownership and permissions fail as root"; }
give_file() { # give_file <source, read as root> <destination, written by the user>
  as_user sh -c 'mkdir -p "${1%/*}" && rm -f "$1" && cat >"$1" && chmod 755 "$1"' sh "$2" <"$1"
}

# Built from the tag over git's https protocol, and only if it is the pinned
# commit. Root builds and owns it; the test user only runs it. The stamp is
# written first, to mark the directory as made here, and gets the commit last,
# so an interrupted or failed install is never taken for whole. A directory
# that holds something and no stamp is never removed.
build_test_git() {
  local src make_args stamp="$TEST_GIT_PREFIX/.lanternfish-complete"
  if [ "$(cat "$stamp" 2>/dev/null)" = "$TEST_GIT_COMMIT" ] \
    && [ "$("$TEST_GIT_PREFIX/bin/git" --version 2>/dev/null)" = "git version $TEST_GIT_VER" ]; then
    return 0
  fi
  # What is there is removed, so the directory must be one made for this git.
  case "$TEST_GIT_PREFIX" in
    */git-"$TEST_GIT_VER") ;;
    *) warn "$TEST_GIT_PREFIX is not named git-$TEST_GIT_VER; left as it is"; return 1 ;;
  esac
  if [ -e "$TEST_GIT_PREFIX" ] && [ ! -f "$stamp" ] \
    && ! { [ -d "$TEST_GIT_PREFIX" ] && [ -z "$(ls -A "$TEST_GIT_PREFIX")" ]; }; then
    warn "$TEST_GIT_PREFIX has no stamp of this script; left as it is (remove it to have git built there)"
    return 1
  fi
  rm -rf "$TEST_GIT_PREFIX" || return 1
  (umask 022 && mkdir -p "$TEST_GIT_PREFIX" && echo incomplete >"$stamp") || return 1
  src="$(mktemp -d)" || return 1
  make_args=(-C "$src/git" -j"$(nproc)" prefix="$TEST_GIT_PREFIX" USE_LIBPCRE2=YesPlease
    NO_RUST=1 NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 NO_GETTEXT=1)
  if git clone -q -c advice.detachedHead=false --depth 1 --branch "v$TEST_GIT_VER" https://github.com/git/git "$src/git" \
    && [ "$(git -C "$src/git" rev-parse "v$TEST_GIT_VER^{commit}")" = "$TEST_GIT_COMMIT" ] \
    && { apt-get update -qq >&2 || true; } \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq build-essential libcurl4-openssl-dev \
      libssl-dev libexpat1-dev zlib1g-dev libpcre2-dev >&2 \
    && (umask 022 && make "${make_args[@]}" all >"$src/make.log" 2>&1 && make "${make_args[@]}" install >>"$src/make.log" 2>&1 \
      && echo "$TEST_GIT_COMMIT" >"$stamp"); then
    rm -rf "$src"
  else
    tail -n 20 "$src/make.log" >&2 2>/dev/null || true
    rm -rf "$src" "$TEST_GIT_PREFIX"
    return 1
  fi
}

prepare_test_user() {
  [ "$(uname -s)" = "Linux" ] && [ "$(id -u)" -eq 0 ] || return 0
  local t uid checkout sysroot dest var src path dir
  for t in useradd runuser getent tar rustup rustc cargo-nextest; do
    have "$t" || { no_user "$t not found"; return 0; }
  done
  if ! id -u "$TEST_USER" >/dev/null 2>&1; then
    echo "cloud-setup: creating the user $TEST_USER to run the tests as (this is root)"
    useradd --create-home --shell /bin/bash "$TEST_USER" || { no_user "useradd $TEST_USER failed"; return 0; }
  fi
  uid="$(id -u "$TEST_USER")" && [ "$uid" != 0 ] || { no_user "$TEST_USER is missing or is root"; return 0; }
  TEST_HOME="$(getent passwd "$TEST_USER" | cut -d: -f6)"
  [ -n "$TEST_HOME" ] && as_user test -w "$TEST_HOME" || { no_user "$TEST_USER cannot write its HOME '$TEST_HOME'"; return 0; }
  checkout="$(pwd -P)"
  as_user test -r "$checkout/Cargo.toml" \
    || { no_user "$TEST_USER cannot read $checkout (clone it outside directories only root can enter)"; return 0; }

  # The pinned toolchain (rustc here reads rust-toolchain.toml), rustup and
  # cargo-nextest, copied: root's own are usually under /root, closed to others.
  sysroot="$(rustc --print sysroot)" || { no_user "rustc --print sysroot failed"; return 0; }
  dest="$TEST_HOME/.rustup/toolchains/${sysroot##*/}"
  if [ "$(as_user "$dest/bin/rustc" -vV 2>/dev/null)" != "$("$sysroot/bin/rustc" -vV)" ]; then
    as_user sh -c 'rm -rf "$1" "$1.partial" && mkdir -p "$1.partial"' sh "$dest" \
      && tar -C "$sysroot" -cf - . | as_user tar -C "$dest.partial" -xf - \
      && as_user mv "$dest.partial" "$dest" \
      || { no_user "the toolchain $sysroot could not be copied"; return 0; }
  fi
  give_file "$(command -v rustup)" "$TEST_HOME/.cargo/bin/rustup" \
    && give_file "$(command -v cargo-nextest)" "$TEST_HOME/.cargo/bin/cargo-nextest" \
    || { no_user "rustup and cargo-nextest could not be copied"; return 0; }
  for t in cargo rustc rustdoc rustfmt cargo-fmt cargo-clippy clippy-driver; do
    as_user ln -sf rustup "$TEST_HOME/.cargo/bin/$t" || { no_user "cannot link $t"; return 0; }
  done

  # The one toolchain is the default too: the script tests make workspaces, and
  # one without a rust-toolchain.toml would have none.
  as_user "$TEST_HOME/.cargo/bin/rustup" default "${sysroot##*/}" >/dev/null 2>&1 \
    || warn "$TEST_USER has no default toolchain; some script tests fail"

  # git refuses a repository another user owns unless it is named as safe.
  if ! as_user git config --global --get-all safe.directory 2>/dev/null | grep -xF "$checkout" >/dev/null; then
    as_user git config --global --add safe.directory "$checkout" || { no_user "git config failed for $TEST_USER"; return 0; }
  fi

  for t in rg ggrep; do
    if ! as_user "$TOOL_DIR/$t" --version 2>/dev/null | grep "$([ "$t" = rg ] && echo ripgrep || echo 'GNU grep')" >/dev/null; then
      warn "$TOOL_DIR/$t is missing or $TEST_USER cannot run it; tests that compare with it fail"
    fi
  done

  local git_var="" git_path=""
  if build_test_git; then
    git_var="LANTERNFISH_GIT=$TEST_GIT_PREFIX/bin/git"
    git_path=":$TEST_GIT_PREFIX/bin"
  else
    warn "git $TEST_GIT_VER (commit $TEST_GIT_COMMIT) could not be fetched, verified or built; $TEST_USER gets the system git, and some history and search tests may fail"
  fi

  # root's PATH, less the directories the user cannot enter.
  path="$TEST_HOME/.cargo/bin$git_path"
  while IFS= read -r dir; do
    case "$dir" in ''|"$HOME"|"$HOME"/*) continue ;; esac
    if as_user test -x "$dir" 2>/dev/null; then path="$path:$dir"; fi
  done < <(printf '%s\n' "$PATH" | tr ':' '\n')

  # All that the user's commands get: what the tests and cargo need.
  local run=(env -i
    HOME="$TEST_HOME" PATH="$path" TMPDIR=/tmp USER="$TEST_USER" LOGNAME="$TEST_USER"
    CARGO_HOME="$TEST_HOME/.cargo" RUSTUP_HOME="$TEST_HOME/.rustup"
    CARGO_TARGET_DIR="$TEST_HOME/target" LANTERNFISH_DATA="$TEST_HOME/lanternfish-data"
    CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0)
  [ -z "$git_var" ] || run+=("$git_var")
  for var in LANG LC_ALL LC_CTYPE TERM HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY \
    http_proxy https_proxy all_proxy no_proxy; do
    [ -z "${!var:-}" ] || run+=("$var=${!var}")
  done
  # A proxy's CA bundle named under /root is closed to the user: give a copy.
  for var in SSL_CERT_FILE CARGO_HTTP_CAINFO GIT_SSL_CAINFO CURL_CA_BUNDLE; do
    src="${!var:-}"
    [ -n "$src" ] || continue
    if [ -f "$src" ] && give_file "$src" "$TEST_HOME/.config/lanternfish-test/$var.crt"; then
      run+=("$var=$TEST_HOME/.config/lanternfish-test/$var.crt")
    else
      warn "$var=$src could not be copied for $TEST_USER; its downloads may fail"
    fi
  done

  run+=(runuser -u "$TEST_USER" --)

  "${run[@]}" cargo fetch --locked >/dev/null \
    || warn "cargo fetch failed as $TEST_USER; the first build there needs the crates"
  "${run[@]}" bash fixtures/make_fixtures.sh >/dev/null \
    || warn "fixtures/make_fixtures.sh failed as $TEST_USER; tests that read the fixtures fail"

  echo "cloud-setup: this is root. Run tests as $TEST_USER (replace the last part, from 'cargo', as needed):"
  printf '  cd %q &&' "$checkout"
  # A proxy's address may hold a password: named here, not printed.
  for var in "${run[@]}"; do
    case "$var" in
      *_PROXY=*|*_proxy=*) printf ' %s="$%s"' "${var%%=*}" "${var%%=*}" ;;
      *) printf ' %q' "$var" ;;
    esac
  done
  printf ' cargo nextest run -p lanternfish-scm --no-fail-fast\n'
}

if [ "${1:-}" = "--test-user" ]; then
  prepare_test_user
  exit 0
fi

if ! have rustup; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
rustup show active-toolchain >/dev/null 2>&1 || rustup toolchain install   # reads rust-toolchain.toml (1.100.1, rustfmt, clippy)

# The version the gate pins, read from where it pins it: it runs with no other.
nextest_pin="$(sed -n 's/^NEXTEST_PIN=//p' scripts/gate.sh)"
case "$(cargo-nextest nextest --version 2>/dev/null | head -n 1) " in
  "cargo-nextest $nextest_pin "*) ;;
  *) cargo install --locked --force cargo-nextest --version "$nextest_pin" ;;
esac

# --- Linux-only tools -------------------------------------------------------
# lanternfish needs git >= 2.46 and defaults to the macOS Homebrew paths
# (/opt/homebrew/bin/{git,rg,ggrep}). On Linux, install the tools and symlink
# them there so the product defaults resolve unchanged. No-op on macOS. Every
# step here only warns on failure: the rest of the setup is still useful.
git_ok() { have git && [ "$(printf '%s\n2.46.0\n' "$(git --version | awk '{print $3}')" | sort -V | head -1)" = "2.46.0" ]; }
# The tool's real path, never one under /opt/homebrew/bin (a link there to
# itself would be a loop).
real_tool() { PATH="$(printf '%s' "$PATH" | tr ':' '\n' | grep -vxF "$TOOL_DIR" | paste -sd: -)" command -v "$1" 2>/dev/null || true; }
link_tool() { # link_tool <name-under-$TOOL_DIR> <tool>
  local t; t="$(real_tool "$2")"
  if [ -n "$t" ]; then $SUDO ln -sf "$t" "$TOOL_DIR/$1"; else warn "$2 not found; $TOOL_DIR/$1 not linked"; fi
}

if [ "$(uname -s)" = "Linux" ]; then
  SUDO=""; [ "$(id -u)" -eq 0 ] || SUDO="sudo"
  export DEBIAN_FRONTEND=noninteractive
  if [ -z "$(real_tool rg)" ] || ! grep --version 2>/dev/null | sed -n 1p | grep 'GNU grep' >/dev/null; then
    { $SUDO apt-get update -qq && $SUDO apt-get install -y -qq ripgrep grep; } || warn "apt-get could not install ripgrep/grep"
  fi
  if ! have ssh-keygen; then # the script tests sign with it
    { $SUDO apt-get update -qq && $SUDO apt-get install -y -qq openssh-client; } || warn "apt-get could not install openssh-client (ssh-keygen); script tests that sign fail"
  fi
  $SUDO mkdir -p "$TOOL_DIR" || warn "cannot create $TOOL_DIR"
  link_tool rg rg
  link_tool ggrep grep

  if ! git_ok; then   # 1st choice: the git-core PPA
    { $SUDO apt-get update -qq && $SUDO apt-get install -y -qq software-properties-common ca-certificates curl \
      && $SUDO add-apt-repository -y ppa:git-core/ppa && $SUDO apt-get update -qq \
      && $SUDO apt-get install -y -qq git; } || warn "git-core PPA unavailable"
    hash -r
  fi
  if ! git_ok; then   # 2nd choice: a release tarball from kernel.org
    GIT_VER=2.47.1
    src="$(mktemp -d)"
    if curl -fsSL "https://www.kernel.org/pub/software/scm/git/git-$GIT_VER.tar.xz" | tar -xJ -C "$src" \
      && $SUDO apt-get install -y -qq build-essential libcurl4-openssl-dev libssl-dev libexpat1-dev zlib1g-dev gettext \
      && make -C "$src/git-$GIT_VER" -j"$(nproc)" prefix=/usr/local NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 NO_GETTEXT=1 all \
      && $SUDO make -C "$src/git-$GIT_VER" prefix=/usr/local NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 NO_GETTEXT=1 install; then
      :
    else
      warn "git $GIT_VER from kernel.org could not be built"
    fi
    rm -rf "$src"
    hash -r
  fi
  if ! git_ok; then   # 3rd choice: the pinned tag cloned from github.com over git's https protocol
    # Archive downloads from GitHub may be refused where a git fetch is not.
    # The tag's commit id is pinned: a clone that does not match is not built.
    GIT_VER=2.47.1
    GIT_COMMIT=92999a42db1c5f43f330e4f2bca4026b5b81576f   # v2.47.1^{commit}
    src="$(mktemp -d)"
    if git clone -q -c advice.detachedHead=false --depth 1 --branch "v$GIT_VER" https://github.com/git/git "$src/git" \
      && [ "$(git -C "$src/git" rev-parse "v$GIT_VER^{commit}")" = "$GIT_COMMIT" ] \
      && { $SUDO apt-get update -qq || true; } \
      && $SUDO apt-get install -y -qq build-essential libcurl4-openssl-dev libssl-dev libexpat1-dev zlib1g-dev \
      && make -C "$src/git" -j"$(nproc)" prefix=/usr/local NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 NO_GETTEXT=1 all \
      && $SUDO make -C "$src/git" prefix=/usr/local NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 NO_GETTEXT=1 install; then
      :
    else
      warn "git $GIT_VER from github.com/git/git (commit $GIT_COMMIT) could not be fetched, verified or built"
    fi
    rm -rf "$src"
    hash -r
  fi
  if git_ok; then
    link_tool git git
  else
    warn "git >= 2.46 not installed (found $(git --version)); tests that need it (history_tools, ui_login sign-in, others using cat-file objectmode) fail here. The environment's network policy must allow ppa.launchpadcontent.net, www.kernel.org or a git fetch from github.com/git/git."
  fi
  echo "cloud-setup: $(git --version), $(rg --version 2>/dev/null | head -1), $(grep --version | head -1)"
fi

for t in git python3 jq; do
  have "$t" || echo "cloud-setup: $t is missing; install it with the image's package manager" >&2
done

git fetch --no-tags origin main >/dev/null 2>&1 || true
echo "cloud-setup: $(rustc --version), $(cargo nextest --version | head -1)"
prepare_test_user

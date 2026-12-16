#!/usr/bin/env bash
# Tool setup for a fresh Linux box or CI runner (git >= 2.46, rg, GNU grep).
# Idempotent: safe to run more than once.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

have() { command -v "$1" >/dev/null 2>&1; }

if ! have rustup; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
rustup show active-toolchain >/dev/null 2>&1 || rustup toolchain install   # reads rust-toolchain.toml (1.100.1, rustfmt, clippy)

if ! have cargo-nextest; then
  cargo install --locked cargo-nextest
fi

# --- Linux-only tools -------------------------------------------------------
# lanternfish needs git >= 2.46 and defaults to the macOS Homebrew paths
# (/opt/homebrew/bin/{git,rg,ggrep}). On Linux, install the tools and symlink
# them there so the product defaults resolve unchanged. No-op on macOS. Every
# step here only warns on failure: the rest of the setup is still useful.
warn() { echo "cloud-setup: WARNING: $*" >&2; }
git_ok() { have git && [ "$(printf '%s\n2.46.0\n' "$(git --version | awk '{print $3}')" | sort -V | head -1)" = "2.46.0" ]; }
# The tool's real path, never one under /opt/homebrew/bin (a link there to
# itself would be a loop).
real_tool() { PATH="$(printf '%s' "$PATH" | tr ':' '\n' | grep -vx '/opt/homebrew/bin' | paste -sd: -)" command -v "$1" 2>/dev/null || true; }
link_tool() { # link_tool <name-under-/opt/homebrew/bin> <tool>
  local t; t="$(real_tool "$2")"
  if [ -n "$t" ]; then $SUDO ln -sf "$t" "/opt/homebrew/bin/$1"; else warn "$2 not found; /opt/homebrew/bin/$1 not linked"; fi
}

if [ "$(uname -s)" = "Linux" ]; then
  SUDO=""; [ "$(id -u)" -eq 0 ] || SUDO="sudo"
  export DEBIAN_FRONTEND=noninteractive
  if [ -z "$(real_tool rg)" ] || ! grep --version 2>/dev/null | head -1 | grep -q 'GNU grep'; then
    { $SUDO apt-get update -qq && $SUDO apt-get install -y -qq ripgrep grep; } || warn "apt-get could not install ripgrep/grep"
  fi
  $SUDO mkdir -p /opt/homebrew/bin || warn "cannot create /opt/homebrew/bin"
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

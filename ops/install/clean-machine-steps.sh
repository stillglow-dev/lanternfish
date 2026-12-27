#!/bin/sh
# The steps of the clean-machine install test, run as the user under test
# (a temporary HOME on this machine, or a fresh user in a container) by
# ops/install/clean-machine.sh, which serves the release and fills
# install.sh for it. POSIX sh; prints one `ok` or `FAIL` line per check.
#
#   sh clean-machine-steps.sh BASE VERSION TRY
#
# BASE     where install.sh is served (https://127.0.0.1:PORT)
# VERSION  the release version
# TRY      1: also --try on a fresh git repository, with searches; 0: the
#          client only
#
# Each install is the documented pipe: install.sh is downloaded, then fed
# to `sh -s --` on standard input. In order: the client; lfrg --version; the
# same again (a re-run); with TRY, --try DIR with an image of this
# version's name but without the quick start's label in the engine
# (refused before any download, the image left; then removed), --try DIR
# with an image of another version in the engine (left as it was), the
# image's label, lfrg's pinned https client file, a search for a symbol
# only the fixture repository holds (exit 0, its line), a search for a
# symbol nobody holds (exit 1: complete, no match), --try again and the
# search again, `lanternfish-quickstart destroy --yes`; then --uninstall.
# The two images the test makes (docker import of an empty archive, no
# download) are removed before Docker is compared. At the
# end HOME must hold exactly what it held at the start, names and the
# content of every file (the test's own repository removed first); empty
# standard directories (.local, .local/bin, .local/share, .local/state,
# .config, .cache) are listed but allowed, and so are BuildKit's
# ~/.docker/.token_seed and .token_seed.lock (docker_own), by name, when
# --try built with buildx. Shell start-up files (.profile,
# .bashrc, .zshrc) are made first when HOME has none, so an edit of one
# shows. TMPDIR (or /tmp) must hold at the end what it held at the start
# (the installer stages its downloads there). With
# TRY, the Docker engine must also hold what it held at the start once the
# image lanternfish/daemon:VERSION, which uninstall leaves by design, is
# removed (the caller checked it was not loaded before), with two named
# exceptions --try's local build leaves by design: the Debian base image
# the installer pins (LF_BASE_IMAGE in the install.sh served), when the
# build pulled it, and BuildKit's build cache (its size from docker builder
# du; with no buildx the classic builder keeps none apart from images).
# Anything else fails, and so does a docker command that does not answer.
set -u
unset CDPATH # with it, cd can go elsewhere, and prints where it went
[ "$#" = 3 ] || { echo "usage: clean-machine-steps.sh BASE VERSION TRY" >&2; exit 2; }
base=$1 v=$2 try=$3
[ "$(id -u)" != 0 ] || { echo "clean-machine-steps.sh: run as a user other than root" >&2; exit 2; }
tmpd=${TMPDIR:-/tmp}
tmpd=${tmpd%/}
L=$(mktemp -d "$tmpd/lfcm-steps.XXXXXX") || exit 2
checks=0 fails=0
ok() { checks=$((checks + 1)); echo "ok   $1"; }
bad() { # name [log]
  checks=$((checks + 1)); fails=$((fails + 1)); echo "FAIL $1"
  if [ -n "${2:-}" ] && [ -f "$2" ]; then tail -40 "$2" | sed 's/^/    /'; fi
}
is() { # name log command...: ok when the command succeeds
  n=$1 l=$2; shift 2
  if "$@"; then ok "$n"; else bad "$n" "$l"; fi
}
install_run() { # log, then installer arguments
  l=$1; shift
  curl -fsSL "$base/install.sh" -o "$L/install.sh" >"$l" 2>&1 || return 90
  cat "$L/install.sh" | sh -s -- "$@" >>"$l" 2>&1
}
# Every entry under HOME, one per line; a regular file with its cksum, so
# a changed file shows as one line gone and one new.
snap_home() {
  (cd "$HOME" && find . -mindepth 1 -print | LC_ALL=C sort | while IFS= read -r p; do
    if [ -f "$p" ] && [ ! -L "$p" ]; then
      printf '%s  cksum %s\n' "$p" "$(cksum <"$p" | awk '{ print $1 "-" $2 }')"
    else
      printf '%s\n' "$p"
    fi
  done)
}
snap_tmp() { find "$tmpd" -mindepth 1 -maxdepth 1 ! -path "$L" -print 2>/dev/null | LC_ALL=C sort; }
snap_docker() { # OUT: fails when a listing fails (an empty list is not taken for a clean one)
  { echo "containers"; docker ps -aq --no-trunc >"$L/snap.part" 2>&1 && LC_ALL=C sort "$L/snap.part" &&
    echo "volumes" && docker volume ls -q >"$L/snap.part" 2>&1 && LC_ALL=C sort "$L/snap.part" &&
    echo "networks" && docker network ls -q --no-trunc >"$L/snap.part" 2>&1 && LC_ALL=C sort "$L/snap.part" &&
    echo "images" && docker images -aq --no-trunc >"$L/snap.part" 2>&1 && LC_ALL=C sort -u "$L/snap.part"; } >"$1" ||
    { cat "$L/snap.part" >>"$1"; return 1; }
}
# docker_left BEFORE AFTER BASE-REF: what the engine holds now that it did
# not hold at the start (or the reverse), less what --try's local build
# leaves by design, each named: the base image (when it was not there at
# the start) and the build cache. Prints the notes and any other
# difference; fails on a difference, or when docker cannot answer.
docker_left() {
  # (docker prints an empty line on standard output for an image it does
  # not hold: only standard error is read for the answer.)
  if ! dl_bid=$(docker image inspect --format '{{.Id}}' "$3" 2>/dev/null); then
    dl_err=$(docker image inspect --format '{{.Id}}' "$3" 2>&1 >/dev/null)
    case "$dl_err" in
      "Error response from daemon: No such image: $3" | "Error: No such image: $3") dl_bid="" ;;
      *) echo "could not tell whether the base image $3 is there: $dl_err"; return 1 ;;
    esac
  fi
  dl_keep=""
  if [ -n "$dl_bid" ] && ! grep -qxF "$dl_bid" "$1"; then
    dl_keep="> $dl_bid"
    echo "note: the Debian base image the build pulled stays: $3 ($dl_bid)"
  fi
  if docker buildx version >/dev/null 2>&1; then
    dl_du=$(docker builder du 2>&1) || { echo "could not read the build cache (docker builder du): $dl_du"; return 1; }
    echo "note: the build cache stays: $(printf '%s\n' "$dl_du" | awk '$1 == "Total:" { print $2 }') in all (docker builder du)"
  else
    # The installer built with the classic builder, whose only cache is
    # images: those are compared below like any other.
    echo "note: no buildx: the classic builder built the image; it keeps no build cache apart from images (compared)"
  fi
  diff "$1" "$2" | grep '^[<>] ' | grep -vxF "${dl_keep:-x}" >"$1.left" || :
  [ ! -s "$1.left" ] || { cat "$1.left"; return 1; }
}
# docker_own LOG ENTRY: whether ENTRY (a line of snap_home, new at the end)
# is one of the files Docker itself writes in ~/.docker when --try's build
# runs on buildx (LOG: that run's output): BuildKit's registry token seed
# and its lock, made the first time a build pulls from a registry, whose
# place is docker's config directory (the installer moves buildx's own
# state out of HOME with BUILDX_CONFIG; it cannot move these without
# replacing your docker configuration), and the ~/.docker directory that
# holds them. By name, and only when a buildx build ran.
docker_own() {
  grep -q '^lanternfish-install: builder:      buildx' "$1" 2>/dev/null &&
    grep -q '^lanternfish-install: building      lanternfish/daemon:' "$1" || return 1
  case "$2" in
    ./.docker | "./.docker/.token_seed  cksum "* | "./.docker/.token_seed.lock  cksum "*) return 0 ;;
  esac
  return 1
}
# docker_desktop_own ENTRY: whether ENTRY is the directory Docker Desktop's
# docker CLI makes on macOS in any HOME it runs under
# (~/Library/Containers/com.docker.docker/Data, and what holds it), by
# name, whatever the installer did.
docker_desktop_own() {
  [ "$(uname -s)" = Darwin ] || return 1
  case "$1" in
    ./Library | ./Library/Containers | ./Library/Containers/com.docker.docker | ./Library/Containers/com.docker.docker/Data) [ -d "$HOME/$1" ] && [ ! -L "$HOME/$1" ] ;;
    *) return 1 ;;
  esac
}
lfrg="$HOME/.local/bin/lfrg"

if [ "$try" = 1 ]; then
  docker version >"$L/docker.txt" 2>&1 && docker compose version >>"$L/docker.txt" 2>&1 ||
    { bad "docker and its compose plugin answer" "$L/docker.txt"; exit 1; }
  snap_docker "$L/docker.before" || { bad "docker lists its containers, volumes, networks and images" "$L/docker.before"; exit 1; }
fi
for f in .profile .bashrc .zshrc; do
  [ -e "$HOME/$f" ] || [ -L "$HOME/$f" ] ||
    printf '# clean-machine test: this file must stay as it is\n' >"$HOME/$f"
done
snap_home >"$L/home.before"
snap_tmp >"$L/tmp.before"

# --- the client ----------------------------------------------------------------
install_run "$L/1.log"; rc=$?
is "client install (curl | sh)" "$L/1.log" [ "$rc" = 0 ]
grep 'ok: signature on MANIFEST' "$L/1.log" | sed -n '1p'
is "lfrg is linked in ~/.local/bin" "$L/1.log" [ -x "$lfrg" ]
"$lfrg" --version >"$L/ver.txt" 2>&1
is "lfrg --version is $v" "$L/ver.txt" grep -qx "lfrg $v" "$L/ver.txt"
install_run "$L/2.log"; rc=$?
is "client install again (a re-run)" "$L/2.log" [ "$rc" = 0 ]
"$lfrg" --version >"$L/ver2.txt" 2>&1
is "lfrg --version after the re-run" "$L/ver2.txt" grep -qx "lfrg $v" "$L/ver2.txt"

# --- the quick start -----------------------------------------------------------
if [ "$try" = 1 ]; then
  probe="lf_clean_probe_$(date +%s)_$$"
  absent="lf_clean_absent_$(date +%s)_$$"
  mkdir -p "$HOME/repos/demo"
  (
    cd "$HOME/repos/demo" &&
      git init -q &&
      printf 'fn %s() -> u32 {\n    42\n}\n' "$probe" >probe.rs &&
      git add probe.rs &&
      git -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false commit -q -m probe
  ) >"$L/git.log" 2>&1
  is "a fixture repository with one commit" "$L/git.log" [ "$?" = 0 ]
  other=lanternfish/daemon:0.0.1
  tar -cf "$L/empty.tar" -T /dev/null 2>"$L/import.log" &&
    docker import "$L/empty.tar" "lanternfish/daemon:$v" >>"$L/import.log" 2>&1 &&
    docker import "$L/empty.tar" "$other" >>"$L/import.log" 2>&1
  is "images of this version's name and of another version, made here (docker import)" "$L/import.log" [ "$?" = 0 ]
  other_id=$(docker image inspect --format '{{.Id}}' "$other" 2>/dev/null)
  install_run "$L/3r.log" --try "$HOME/repos"; rc=$?
  is "--try DIR with this version's name on an image without the label: refused" "$L/3r.log" [ "$rc" != 0 ]
  is "... naming the label, before any download" "$L/3r.log" grep -q "without the label dev.lanternfish.quickstart-tls.*nothing was downloaded" "$L/3r.log"
  docker image rm "lanternfish/daemon:$v" >"$L/rmi0.log" 2>&1
  is "... and the image is left as it was (removed here)" "$L/rmi0.log" [ "$?" = 0 ]
  install_run "$L/3.log" --try "$HOME/repos"; rc=$?
  is "--try DIR (client, quick start, image, up)" "$L/3.log" [ "$rc" = 0 ]
  other_now=$(docker image inspect --format '{{.Id}}' "$other" 2>/dev/null)
  is "the image of another version is left as it was" "$L/3.log" [ -n "$other_id" -a "$other_now" = "$other_id" ]
  docker image inspect --format '{{index .Config.Labels "dev.lanternfish.quickstart-tls"}}' "lanternfish/daemon:$v" >"$L/label.txt" 2>&1
  is "the image built carries dev.lanternfish.quickstart-tls=1" "$L/label.txt" grep -qx 1 "$L/label.txt"
  ct="$HOME/.config/lanternfish/client.toml"
  is "lfrg's client file: the https server and its pin" "$L/3.log" grep -q '^server = "https://127.0.0.1:' "$ct"
  is "... with the pin" "$L/3.log" grep -q '^pin = "sha256/' "$ct"
  search() { # n: the probe is found, the absent symbol is not
    "$lfrg" "$probe" >"$L/s$1.txt" 2>&1; rc=$?
    is "search $1: the probe is found (exit 0)" "$L/s$1.txt" [ "$rc" = 0 ]
    is "search $1: its line, repository and path" "$L/s$1.txt" grep -q "/demo/probe.rs:fn $probe() -> u32 {" "$L/s$1.txt"
    is "search $1: the answer says it is complete" "$L/s$1.txt" grep -q '^lfrg: complete' "$L/s$1.txt"
    "$lfrg" "$absent" >"$L/a$1.txt" 2>&1; rc=$?
    is "search $1: a symbol no repository holds: complete, no match (exit 1)" "$L/a$1.txt" [ "$rc" = 1 ]
  }
  search 1
  install_run "$L/4.log" --try "$HOME/repos"; rc=$?
  is "--try DIR again (a re-run)" "$L/4.log" [ "$rc" = 0 ]
  search 2
  "$HOME/.local/bin/lanternfish-quickstart" destroy --yes >"$L/5.log" 2>&1; rc=$?
  is "lanternfish-quickstart destroy --yes" "$L/5.log" [ "$rc" = 0 ]
  docker image rm "$other" >"$L/rmi1.log" 2>&1
  is "the image of another version, removed here" "$L/rmi1.log" [ "$?" = 0 ]
else
  echo "not tested: --try (no Docker engine for this run)"
fi

# --- uninstall -------------------------------------------------------------------
install_run "$L/6.log" --uninstall; rc=$?
is "uninstall (--uninstall)" "$L/6.log" [ "$rc" = 0 ]
if [ ! -e "$lfrg" ] && [ ! -L "$lfrg" ]; then ok "lfrg is gone"; else bad "lfrg is gone" "$L/6.log"; fi
rm -rf "$HOME/repos"
snap_home >"$L/home.after"
: >"$L/left"
# The standard directories an installer may create and leave, when they
# hold nothing but each other (empty).
xdg() { case "$1" in ./.local | ./.local/bin | ./.local/share | ./.local/state | ./.config | ./.cache) return 0 ;; esac; return 1; }
LC_ALL=C comm -13 "$L/home.before" "$L/home.after" >"$L/new"
while IFS= read -r p; do
  if xdg "$p" && [ -d "$HOME/$p" ] && [ ! -L "$HOME/$p" ]; then
    inner_ok=1
    for q in $(cd "$HOME" && find "$p" -mindepth 1 -print); do
      if ! xdg "$q" || [ ! -d "$HOME/$q" ] || [ -L "$HOME/$q" ]; then inner_ok=0; fi
    done
    if [ "$inner_ok" = 1 ]; then echo "note: empty directory left: ~/${p#./}"; continue; fi
  fi
  if docker_desktop_own "$p"; then echo "note: Docker Desktop's own directory left: ~/${p#./} (its docker CLI makes it in any HOME)"; continue; fi
  if docker_own "$L/3.log" "$p"; then q=${p%%  cksum *}; echo "note: Docker's own file left: ~/${q#./} (BuildKit's registry token seed: the buildx build pulled)"; continue; fi
  echo "$p" >>"$L/left"
done <"$L/new"
LC_ALL=C comm -23 "$L/home.before" "$L/home.after" | sed 's/^/removed: /' >>"$L/left"
if [ -s "$L/left" ]; then
  bad "nothing left in HOME" "$L/left"
else
  ok "nothing left in HOME"
fi
snap_tmp >"$L/tmp.after"
LC_ALL=C comm -13 "$L/tmp.before" "$L/tmp.after" >"$L/tmp.left"
if [ -s "$L/tmp.left" ]; then
  bad "nothing left in TMPDIR ($tmpd)" "$L/tmp.left"
else
  ok "nothing left in TMPDIR ($tmpd)"
fi
if [ "$try" = 1 ]; then
  if docker image inspect "lanternfish/daemon:$v" >/dev/null 2>&1; then
    echo "note: lanternfish/daemon:$v stays loaded after uninstall (as documented); removing it"
    docker image rm "lanternfish/daemon:$v" >"$L/rmi.log" 2>&1 || bad "docker image rm lanternfish/daemon:$v" "$L/rmi.log"
  else
    bad "lanternfish/daemon:$v was loaded by --try"
  fi
  base_ref=$(sed -n "s/^ *LF_BASE_IMAGE='\([^']*\)'\$/\1/p" "$L/install.sh")
  if [ "$(printf '%s\n' "$base_ref" | grep -c .)" != 1 ]; then
    bad "the install.sh served names one base image (LF_BASE_IMAGE)"
  elif ! snap_docker "$L/docker.after"; then
    bad "docker lists its containers, volumes, networks and images" "$L/docker.after"
  elif docker_left "$L/docker.before" "$L/docker.after" "$base_ref" >"$L/docker.diff" 2>&1; then
    cat "$L/docker.diff"
    ok "nothing left in Docker but the base image and the build cache (containers, volumes, networks, images)"
  else
    bad "nothing left in Docker but the base image and the build cache (containers, volumes, networks, images)" "$L/docker.diff"
  fi
fi
rm -rf "$L"
echo "clean-machine-steps.sh: $checks checks, $fails failed"
[ "$fails" = 0 ]

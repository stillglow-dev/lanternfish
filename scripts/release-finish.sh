#!/usr/bin/env bash
# The release maintainer's one local step, after the release workflow
# (.github/workflows/release-amd64.yml) has built every asset:
#
#   scripts/release-finish.sh --version X.Y.Z --key PATH --tap DIR
#                             --tap-commit SHA --out OUT ARTIFACT
#
# ARTIFACT  the workflow's artifact, unpacked: ARTIFACT/release (the
#           assembled release: MANIFEST and every asset it lists, unsigned,
#           or already signed elsewhere with MANIFEST.sig beside it) and
#           ARTIFACT/image-sources/lanternfish-image-sources-X.Y.Z.tar.
# --key     the release key: an OpenSSH private key file (or an
#           ed25519-sk handle) listed in ops/release/allowed_signers for
#           both namespaces, lanternfish-release and lanternfish-installer.
# --tap     a checkout of the Homebrew tap; its scripts/gen-lfrg-formula.py
#           writes the formula. The tap is only read.
# --tap-commit  the full commit id of the tap whose generator you have
#           read: the tap checkout must be at that commit, with no changed
#           or untracked file. The generator is another repository's code
#           and runs on the machine that holds the release key, so it is
#           pinned by hand, not taken from whatever was last pulled.
# --out     a directory that must not exist; it is written whole or not
#           at all (OUT.partial, renamed at the end).
#
# In order, stopping at the first refusal (nothing is left in OUT):
#   1. this checkout is the release's: its workspace version is X.Y.Z,
#      HEAD is the commit every BUILDINFO names, and no tracked file is
#      changed and no untracked file is present (the installer template
#      and allowed_signers used below are the release commit's own); the
#      tap checkout is clean and at --tap-commit;
#   2. ARTIFACT/release verifies as the complete release of X.Y.Z
#      (scripts/release-manifest.sh verify --complete: every asset of the
#      install contract, each sha256, each BUILDINFO, each image and the
#      quick-start archive read); the image-sources tar is X.Y.Z's;
#   3. a copy of the release is signed (scripts/release-sign.sh) unless it
#      holds MANIFEST.sig already; either way the signature is checked
#      against ops/release/allowed_signers (principal
#      release@lanternfish.io, namespace lanternfish-release);
#   4. install.sh is filled for X.Y.Z (scripts/release-installer.sh, the
#      release's download URL https://github.com/stillglow-dev/lanternfish/
#      releases/download/vX.Y.Z) and signed in the namespace
#      lanternfish-installer (release-sign.sh --installer), checked;
#   5. the formula is written by the tap's generator from the signed
#      MANIFEST, with the same download URL;
#   6. OUT/PUBLISH.txt: the publish commands, printed, in a safe order
#      (assets, then the installer, then the formula). The installer files
#      are attached to the draft release with the assets, before it is made
#      public (with immutable releases a published release's files are
#      fixed); the site publishes the installer in step 2. The image
#      archives' upload is printed as held (commented out): how the
#      sources of their GPL-licensed packages are offered is not decided.
#
# OUT holds release/ (the files of the GitHub release, MANIFEST.sig
# included), image-sources/, installer/install.sh and install.sh.sig,
# tap/Formula/lfrg.rb and PUBLISH.txt. Nothing is published, pushed,
# tagged or uploaded: this script runs no gh, no git command that writes,
# no curl. The input ARTIFACT is never changed.
#
# Exit 2 for a bad argument, 1 for a refusal (or release-sign.sh's own
# exit status).
set -euo pipefail
unset SSH_AUTH_SOCK SSH_AGENT_PID
export LC_ALL=C
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
AS="$ROOT/ops/release/allowed_signers"
PRINCIPAL=release@lanternfish.io
REPO=stillglow-dev/lanternfish
DL="https://github.com/$REPO/releases/download"
SITE=https://lanternfish.io

die2() { echo "release-finish.sh: $*; nothing written" >&2; exit 2; }
VERSION="" KEY="" TAP="" TAPC="" OUT="" ART=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) [[ $# -ge 2 ]] || die2 "--version needs X.Y.Z"; VERSION="$2"; shift ;;
    --key) [[ $# -ge 2 ]] || die2 "--key needs a path"; KEY="$2"; shift ;;
    --tap) [[ $# -ge 2 ]] || die2 "--tap needs a directory"; TAP="$2"; shift ;;
    --tap-commit) [[ $# -ge 2 ]] || die2 "--tap-commit needs a commit id"; TAPC="$2"; shift ;;
    --out) [[ $# -ge 2 ]] || die2 "--out needs a directory"; OUT="$2"; shift ;;
    -h|--help) awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; exit 0 ;;
    -*) die2 "unknown argument $1 (see --help)" ;;
    *) [[ -z "$ART" ]] || die2 "one ARTIFACT only"; ART="$1" ;;
  esac
  shift
done
[[ -n "$VERSION" ]] || die2 "no --version X.Y.Z"
[[ "$VERSION" =~ ^(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})$ ]] ||
  die2 "--version must be X.Y.Z (digits only, no v, no -dirty): $VERSION"
[[ -n "$KEY" ]] || die2 "no --key: the release key's path"
[[ -f "$KEY" && -r "$KEY" ]] || die2 "--key $KEY is not a readable file"
[[ -n "$TAP" ]] || die2 "no --tap: a checkout of the Homebrew tap"
GEN="$TAP/scripts/gen-lfrg-formula.py"
[[ -f "$GEN" ]] || die2 "--tap $TAP has no scripts/gen-lfrg-formula.py"
[[ -n "$TAPC" ]] || die2 "no --tap-commit: the full commit id of the tap whose generator you have read"
[[ "$TAPC" =~ ^[0-9a-f]{40}$ ]] || die2 "--tap-commit must be a full commit id (40 hex): $TAPC"
[[ -n "$OUT" ]] || die2 "no --out directory"
[[ -n "$ART" ]] || die2 "no ARTIFACT directory"

die() { echo "release-finish.sh: $*; nothing written" >&2; exit 1; }
[[ ! -e "$OUT" && ! -L "$OUT" ]] || die "$OUT exists (give a new --out)"
[[ ! -e "$OUT.partial" && ! -L "$OUT.partial" ]] || die "$OUT.partial exists (a stopped run's; remove it)"
OUT_PARENT="$(cd "$(dirname "$OUT")" 2>/dev/null && pwd -P)" || die "the parent of $OUT does not exist"
OUT="$OUT_PARENT/$(basename "$OUT")"
REL="$ART/release"
SRCS="$ART/image-sources/lanternfish-image-sources-$VERSION.tar"

# --- 1. the version, then this checkout ---------------------------------------
[[ -d "$REL" && ! -L "$REL" ]] || die "no release directory $REL (the workflow artifact's release/)"
[[ -f "$REL/MANIFEST" && ! -L "$REL/MANIFEST" ]] || die "no MANIFEST in $REL"
head="$(head -1 "$REL/MANIFEST")"
[[ "$head" == "lanternfish-release $VERSION" ]] ||
  die "the MANIFEST names ${head#lanternfish-release }, not --version $VERSION"
cver="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' "$ROOT/Cargo.toml")"
[[ "$cver" == "$VERSION" ]] ||
  die "this checkout ($ROOT) is version ${cver:-unknown}, not $VERSION: run from a checkout of the release commit"
python3 -I "$ROOT/ops/release/manifest.py" verify --complete "$REL" ||
  die "$REL is not the complete, verified release of $VERSION"
COMMIT="$(python3 -I - "$REL" <<'PY'
import glob, json, os, sys
cs = set()
for p in glob.glob(os.path.join(sys.argv[1], "BUILDINFO-*.json")):
    with open(p) as f:
        cs.add(json.load(f).get("commit"))
if len(cs) != 1:
    sys.exit("BUILDINFO files name %d commits" % len(cs))
print(cs.pop())
PY
)" || die "cannot read the release commit"
[[ "$COMMIT" =~ ^[0-9a-f]{40}$ ]] || die "the release commit is not 40 hex: $COMMIT"
HEAD_C="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null)" || die "$ROOT is not a git checkout"
[[ "$HEAD_C" == "$COMMIT" ]] ||
  die "this checkout is at commit $HEAD_C, the release was built from $COMMIT: check out the release commit"
dirty="$(git -C "$ROOT" status --porcelain --untracked-files=normal 2>/dev/null)" || die "git status failed in $ROOT"
[[ -z "$dirty" ]] || { printf '%s\n' "$dirty" >&2; die "this checkout is not clean (above): the installer and keys must be the release commit's"; }
TAP_ABS="$(cd "$TAP" && pwd -P)"
TAP_COMMIT="$(git -C "$TAP_ABS" rev-parse HEAD 2>/dev/null)" || die "--tap $TAP is not a git checkout"
[[ "$TAP_COMMIT" == "$TAPC" ]] ||
  die "the tap checkout is at $TAP_COMMIT, not --tap-commit $TAPC: read the generator at the commit you name"
tdirty="$(git -C "$TAP_ABS" status --porcelain --untracked-files=normal 2>/dev/null)" || die "git status failed in $TAP_ABS"
[[ -z "$tdirty" ]] || { printf '%s\n' "$tdirty" >&2; die "the tap checkout is not clean (above): the generator run must be the one at --tap-commit"; }

# --- 2. the image sources --------------------------------------------------------
[[ -f "$SRCS" && ! -L "$SRCS" ]] || die "no $SRCS (the workflow artifact's image-sources/)"
python3 -I - "$SRCS" "lanternfish-image-sources-$VERSION" <<'PY' || die "$SRCS is not the image sources of $VERSION"
import sys, tarfile
path, top = sys.argv[1], sys.argv[2]
need = {top + "/" + n for n in ("README", "PACKAGES.tsv", "SOURCES.tsv")}
try:
    with tarfile.open(path, "r:") as t:
        names = set()
        for m in t:
            n = m.name.rstrip("/")
            if n != top and not n.startswith(top + "/"):
                sys.exit("image-sources: %r is outside %s/" % (n[:80], top))
            if not (m.isfile() or m.isdir()):
                sys.exit("image-sources: %r is not a file or directory" % n[:80])
            names.add(n)
except (tarfile.TarError, OSError) as e:
    sys.exit("image-sources: not a readable tar: %s" % e)
if need - names:
    sys.exit("image-sources: no %s" % ", ".join(sorted(need - names)))
PY

# --- 3. a signed copy of the release ---------------------------------------------
P="$OUT.partial"
done_ok=0
cleanup() { local rc=$?; [[ "$done_ok" == 1 ]] || rm -rf "$P"; exit "$rc"; }
trap cleanup EXIT
mkdir "$P"
mkdir -p "$P/release" "$P/image-sources" "$P/installer" "$P/tap/Formula"
names="$(sed 1d "$REL/MANIFEST" | awk '{ print $2 }')"
for n in MANIFEST $names; do cp -p "$REL/$n" "$P/release/$n"; done
SIGNED_BEFORE=0
if [[ -e "$REL/MANIFEST.sig" || -L "$REL/MANIFEST.sig" ]]; then
  [[ -f "$REL/MANIFEST.sig" && ! -L "$REL/MANIFEST.sig" ]] || die "$REL/MANIFEST.sig is not a regular file"
  cp -p "$REL/MANIFEST.sig" "$P/release/MANIFEST.sig"
  SIGNED_BEFORE=1
fi
python3 -I "$ROOT/ops/release/manifest.py" verify --complete "$P/release" >/dev/null ||
  die "the copy of the release does not verify"
if [[ "$SIGNED_BEFORE" == 0 ]]; then
  rc=0; bash "$ROOT/scripts/release-sign.sh" --key "$KEY" "$P/release" || rc=$?
  [[ "$rc" == 0 ]] || { echo "release-finish.sh: release-sign.sh refused the MANIFEST; nothing written" >&2; exit "$rc"; }
else
  echo "release-finish.sh: $REL holds a MANIFEST.sig already: checking it, not signing again"
fi
ssh-keygen -Y verify -f "$AS" -I "$PRINCIPAL" -n lanternfish-release \
  -s "$P/release/MANIFEST.sig" <"$P/release/MANIFEST" ||
  die "MANIFEST.sig does not verify against $AS (principal $PRINCIPAL, namespace lanternfish-release)"
python3 -I "$ROOT/ops/release/manifest.py" verify --complete "$P/release" >/dev/null ||
  die "the signed release does not verify"

# --- 4. the installer and its signature ------------------------------------------
bash "$ROOT/scripts/release-installer.sh" --version "$VERSION" --out "$P/installer/install.sh" ||
  die "release-installer.sh refused"
grep -qxF "  LF_BASE_URL='$DL/v$VERSION'" "$P/installer/install.sh" ||
  die "the filled installer does not download from $DL/v$VERSION"
rc=0; bash "$ROOT/scripts/release-sign.sh" --key "$KEY" --installer "$P/installer/install.sh" || rc=$?
[[ "$rc" == 0 ]] || { echo "release-finish.sh: release-sign.sh refused to sign the installer (namespace lanternfish-installer); nothing written" >&2; exit "$rc"; }
ssh-keygen -Y verify -f "$AS" -I "$PRINCIPAL" -n lanternfish-installer \
  -s "$P/installer/install.sh.sig" <"$P/installer/install.sh" ||
  die "install.sh.sig does not verify (namespace lanternfish-installer)"

# --- 5. the formula ------------------------------------------------------------------
python3 -I "$TAP_ABS/scripts/gen-lfrg-formula.py" --manifest "$P/release/MANIFEST" --version "$VERSION" \
  --base-url "$DL/v$VERSION" --out "$P/tap/Formula/lfrg.rb" ||
  die "the tap's gen-lfrg-formula.py refused"
[[ -s "$P/tap/Formula/lfrg.rb" ]] || die "gen-lfrg-formula.py wrote no formula"

cp -p "$SRCS" "$P/image-sources/"

# --- 6. the publish commands -----------------------------------------------------------
q() { printf '%q' "$1"; }
files="" images=""
for n in $names; do
  case "$n" in lanternfish-daemon-*.tar.gz) images="$images $n" ;; *) files="$files $n" ;; esac
done
sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
V="$VERSION" T="v$VERSION"
{
  echo "lanternfish $V: publish commands (scripts/release-finish.sh)"
  echo "release commit $COMMIT; tap commit $TAP_COMMIT; written $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "Nothing below has been run. Run it by hand, in this order, and stop at the first failure."
  echo
  echo "Before step 1"
  echo "  - Run the clean-machine install tests on this directory (docs/releasing.md):"
  echo "      $(q "$ROOT/ops/install/clean-machine.sh") --release $(q "$OUT/release") host"
  echo "  - The image archives in release/ carry GPL-licensed Debian packages. How their"
  echo "    sources are offered is not decided yet; until it is, the image archives and"
  echo "    image-sources/lanternfish-image-sources-$V.tar are not uploaded anywhere (their"
  echo "    lines below are held, commented out), and --try does not work from this release."
  echo "    If the repository has immutable releases on, a published release takes no new"
  echo "    files: decide before step 1, or this release stays without images."
  echo
  echo "1. Assets: the tag and the GitHub release"
  echo "  cd $(q "$ROOT")"
  echo "  git tag -a $T $COMMIT -m 'lanternfish $V'"
  echo "  git push origin refs/tags/$T"
  echo "  gh release create $T --repo $REPO --verify-tag --draft --title 'lanternfish $V' --notes 'lanternfish $V'"
  echo "  cd $(q "$OUT/release")"
  # shellcheck disable=SC2086  # one name per word, checked by verify
  echo "  gh release upload $T --repo $REPO MANIFEST MANIFEST.sig $(echo $files)"
  echo "  # held until the way the image's GPL sources are offered is decided (see above):"
  # shellcheck disable=SC2086
  echo "  #   gh release upload $T --repo $REPO $(echo $images)"
  echo "  #   gh release upload $T --repo $REPO $(q "$OUT/image-sources/lanternfish-image-sources-$V.tar")"
  echo "  # the installer, attached to the draft (a published release's files may be fixed):"
  echo "  gh release upload $T --repo $REPO $(q "$OUT/installer/install.sh") $(q "$OUT/installer/install.sh.sig")"
  echo "  gh release edit $T --repo $REPO --draft=false"
  echo "  curl -fsSL $DL/$T/MANIFEST | cmp - MANIFEST"
  echo "  curl -fsSL $DL/$T/MANIFEST.sig | cmp - MANIFEST.sig"
  echo
  echo "2. The installer on the site (after the assets are public: it downloads them)"
  echo "  cd $(q "$OUT/installer")"
  echo "  In a checkout of the site: copy install.sh and install.sh.sig to install/$T/"
  echo "  (immutable: never replaced), point /install.sh at /install/$T/install.sh with a"
  echo "  short-cache redirect, and deploy as the site's README says. Then:"
  echo "  curl -fsSL $SITE/install/$T/install.sh | cmp - install.sh"
  echo "  curl -fsSL $SITE/install/$T/install.sh.sig | cmp - install.sh.sig"
  echo "  curl -fsSL $SITE/install.sh | cmp - install.sh"
  echo
  echo "3. The formula (after the assets are public: brew downloads them)"
  echo "  cd $(q "$TAP_ABS")"
  echo "  cp $(q "$OUT/tap/Formula/lfrg.rb") Formula/lfrg.rb"
  echo "  git diff -- Formula/lfrg.rb"
  echo "  git commit -m 'lfrg $V' -- Formula/lfrg.rb"
  echo "  git push"
  echo
  echo "Files written (sha256)"
  for f in release/MANIFEST release/MANIFEST.sig installer/install.sh installer/install.sh.sig \
    tap/Formula/lfrg.rb "image-sources/lanternfish-image-sources-$V.tar"; do
    echo "  $(sha "$P/$f")  $f"
  done
  if [[ "$SIGNED_BEFORE" == 1 ]]; then
    echo "  (release/MANIFEST.sig was in the artifact; it was checked, not made here)"
  fi
} >"$P/PUBLISH.txt"
mv "$P" "$OUT"
done_ok=1
echo
cat "$OUT/PUBLISH.txt"
echo
echo "release-finish.sh: wrote $OUT; the commands above are in $OUT/PUBLISH.txt"

#!/usr/bin/env bash
# Tests of scripts/release-manifest.sh (assemble, verify) and
# scripts/release-sign.sh (R127), on fixture release outputs: no docker,
# no cargo, no network, no real key. The sign step runs the real
# ssh-keygen with throwaway keys made in a temp directory and removed with
# it (signing with the release key is done by the release maintainer).
#
# The MANIFEST format: line 1
# `lanternfish-release <version>`, then `<sha256>  <name>` lines only. The
# test also runs the draft installer's own parse (ops/install/
# install.sh.draft, its awk line) and the operator's `shasum -c` line on
# the result.
set -uo pipefail
for v in $(compgen -e); do
  case "$v" in
    LF_*|LANTERNFISH_*|GIT_*|BASH_ENV|ENV|CDPATH|SSH_AUTH_SOCK) unset "$v" 2>/dev/null ;;
  esac
done
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
RM="$ROOT/scripts/release-manifest.sh"
RS="$ROOT/scripts/release-sign.sh"
TMP="$(mktemp -d)" || exit 1
[ -d "$TMP" ] || exit 1
TMP="$(cd "$TMP" && pwd -P)"
trap 'rm -rf "$TMP"' EXIT
FAILS=0 CHECKS=0

check() { # name, wanted exit, got exit, output, pattern the output must hold
  CHECKS=$((CHECKS + 1))
  if [ "$2" != "$3" ] || ! grep -q -- "$5" <<<"$4"; then
    echo "FAIL $1: exit $3 (wanted $2), output:"
    printf '%s\n' "$4" | sed 's/^/    /'
    FAILS=$((FAILS + 1))
  else
    echo "ok   $1"
  fi
}
truth() { # name, condition result (0 = ok)
  CHECKS=$((CHECKS + 1))
  if [ "$2" = 0 ]; then echo "ok   $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi
}

V=0.1.0
C=0123456789abcdef0123456789abcdef01234567
sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
size() { wc -c <"$1" | tr -d ' '; }

# linux OUT TARGET ARCH [VERSION] [COMMIT]: a release.sh output for one
# Linux target, with the server tarball, the client tarball (static musl,
# its own triple), the loose binaries, SHA256SUMS and BUILDINFO.json
# (files, the server binaries' glibc floors, lfrg's static target).
linux() {
  local d="$1" t="$2" a="$3" v="${4:-$V}" c="${5:-$C}"
  local m="${2%-gnu}-musl"
  mkdir -p "$d"
  echo "server $t $v" >"$d/lanternfish-$v-$t.tar.gz"
  echo "client $m $v" >"$d/lanternfish-client-$v-$m.tar.gz"
  echo "daemon $a" >"$d/lanternfish-daemon"; echo "cli $a" >"$d/lanternfish"; echo "lfrg $a" >"$d/lfrg"
  (cd "$d" && shasum -a 256 "lanternfish-$v-$t.tar.gz" "lanternfish-client-$v-$m.tar.gz" \
    lanternfish-daemon lanternfish lfrg >SHA256SUMS)
  cat >"$d/BUILDINFO.json" <<JSON
{
  "version": "$v",
  "commit": "$c",
  "source_date_epoch": 1765000000,
  "target": "$t",
  "toolchain": "rustc 1.100.1",
  "builder": "rust:1.100.1-slim-trixie@sha256:x",
  "cargo_lock_sha256": "00",
  "profile": "dist",
  "glibc_floor": {"lanternfish-daemon": "2.34", "lanternfish": "2.34"},
  "static": {"lfrg": "$m"},
  "files": [
    {"name": "lanternfish-$v-$t.tar.gz", "size": $(size "$d/lanternfish-$v-$t.tar.gz"), "sha256": "$(sha "$d/lanternfish-$v-$t.tar.gz")"},
    {"name": "lanternfish-client-$v-$m.tar.gz", "size": $(size "$d/lanternfish-client-$v-$m.tar.gz"), "sha256": "$(sha "$d/lanternfish-client-$v-$m.tar.gz")"}
  ]
}
JSON
}
# darwin OUT: the darwin-arm64 client output (no server tarball, no glibc).
darwin() {
  local d="$1" t=aarch64-apple-darwin
  mkdir -p "$d"
  echo "client $t $V" >"$d/lanternfish-client-$V-$t.tar.gz"
  echo "lfrg macho" >"$d/lfrg"
  (cd "$d" && shasum -a 256 "lanternfish-client-$V-$t.tar.gz" lfrg >SHA256SUMS)
  cat >"$d/BUILDINFO.json" <<JSON
{
  "version": "$V",
  "commit": "$C",
  "source_date_epoch": 1765000000,
  "target": "$t",
  "toolchain": "rustc 1.100.1",
  "builder": "native",
  "cargo_lock_sha256": "00",
  "profile": "dist",
  "macos_min": "11.0",
  "files": [
    {"name": "lanternfish-client-$V-$t.tar.gz", "size": $(size "$d/lanternfish-client-$V-$t.tar.gz"), "sha256": "$(sha "$d/lanternfish-client-$V-$t.tar.gz")"}
  ]
}
JSON
}
fresh() { # the three standard inputs under $TMP/in
  rm -rf "$TMP/in" "$TMP/m"
  linux "$TMP/in/amd" x86_64-unknown-linux-gnu amd64
  echo "image amd64" >"$TMP/in/amd/lanternfish-daemon-$V-amd64.tar.gz"
  (cd "$TMP/in/amd" && shasum -a 256 "lanternfish-daemon-$V-amd64.tar.gz" >IMAGE-SHA256SUMS)
  linux "$TMP/in/arm" aarch64-unknown-linux-gnu arm64
  darwin "$TMP/in/mac"
}
asm() { out="$(bash "$RM" assemble --out "$TMP/m" "$@" 2>&1)"; rc=$?; }
ver() { out="$(bash "$RM" verify "$TMP/m" 2>&1)"; rc=$?; }

# --- assemble and verify: the good case -------------------------------------
fresh
asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
check "assemble: three targets" 0 "$rc" "$out" "MANIFEST"
ver
check "verify: the assembled directory passes" 0 "$rc" "$out" "ok"
truth "MANIFEST line 1 names the version" "$([ "$(sed -n 1p "$TMP/m/MANIFEST" 2>/dev/null)" = "lanternfish-release $V" ]; echo $?)"
bad="$(sed 1d "$TMP/m/MANIFEST" 2>/dev/null | grep -cvE '^[0-9a-f]{64}  [A-Za-z0-9._+-]+$')"
truth "MANIFEST: every other line is <sha256>  <name>" "$([ "$bad" = 0 ] && [ -s "$TMP/m/MANIFEST" ]; echo $?)"
for n in "lanternfish-client-$V-aarch64-apple-darwin.tar.gz" "lanternfish-client-$V-x86_64-unknown-linux-musl.tar.gz" \
  "lanternfish-client-$V-aarch64-unknown-linux-musl.tar.gz" "lanternfish-$V-x86_64-unknown-linux-gnu.tar.gz" \
  "lanternfish-daemon-$V-amd64.tar.gz" "BUILDINFO-aarch64-apple-darwin.json" "BUILDINFO-x86_64-unknown-linux-gnu.json"; do
  truth "MANIFEST lists $n" "$(grep -qE "^[0-9a-f]{64}  ${n//./\\.}\$" "$TMP/m/MANIFEST" 2>/dev/null; echo $?)"
done
truth "MANIFEST lists no loose binary" "$(! grep -qE '  (lfrg|lanternfish|lanternfish-daemon|SHA256SUMS|BUILDINFO\.json)$' "$TMP/m/MANIFEST" 2>/dev/null; echo $?)"
# The draft installer (install.sh.draft) end to end over the assembled
# MANIFEST: its own lf_detect_target (uname stubbed), its own archive name
# line and its own awk line, read out of the draft, not copied here. The
# fixture names follow build-inner.sh's (checked below), so the name the
# installer asks for is the name the build writes.
INST="$ROOT/ops/install/install.sh.draft"
inst_lookup() { # uname -s, uname -m: prints "<archive> <hash>" as the installer takes them
  local os="$1" arch="$2"
  (
    eval "$(sed '$d' "$INST")" || exit 9
    uname() { case "$1" in -s) echo "$os" ;; -m) echo "$arch" ;; *) exit 9 ;; esac; }
    sysctl() { echo 0; }
    lf_die() { echo "lf_die: $*"; exit 8; }
    LF_VERSION=$V lf_tmp="$TMP/m"
    lf_detect_target
    eval "$(grep -E '^  lf_archive=' "$INST")"
    eval "$(grep -E '^  lf_want=\$\(awk ' "$INST" | sed 's/ ||$//')" || { echo "no single entry for $lf_archive"; exit 7; }
    echo "$lf_archive $lf_want"
  ) 2>&1
}
for h in "Linux x86_64 amd" "Linux amd64 amd" "Linux aarch64 arm" "Darwin arm64 mac"; do
  set -- $h
  got="$(inst_lookup "$1" "$2")"
  a="${got%% *}"
  truth "the draft installer on $1 $2 finds its archive's hash in the MANIFEST ($got)" \
    "$([ -n "$a" ] && [ -f "$TMP/in/$3/$a" ] && [ "$got" = "$a $(sha "$TMP/in/$3/$a")" ]; echo $?)"
done
truth "the draft installer reaches every client archive the MANIFEST lists" \
  "$([ "$(grep -c '  lanternfish-client-' "$TMP/m/MANIFEST")" = 3 ]; echo $?)"
truth "build-inner.sh names the Linux client archive as the fixtures do" \
  "$(grep -qF 'CTARGET="${TARGET%-gnu}-musl"' "$ROOT/ops/release/build-inner.sh" &&
    grep -qF 'CNAME="lanternfish-client-${LF_VERSION}-${CTARGET}"' "$ROOT/ops/release/build-inner.sh"; echo $?)"
out="$(cd "$TMP/m" 2>/dev/null && sed 1d MANIFEST | shasum -a 256 -c 2>&1)"; rc=$?
check "the operator's sed 1d | shasum -c passes" 0 "$rc" "$out" "OK"
# The sizes and the glibc floor travel in BUILDINFO-<target>.json.
truth "BUILDINFO-x86_64 keeps the glibc floor and lfrg's static target" "$(grep -q '"lanternfish-daemon": "2.34"' "$TMP/m/BUILDINFO-x86_64-unknown-linux-gnu.json" && grep -q '"lfrg": "x86_64-unknown-linux-musl"' "$TMP/m/BUILDINFO-x86_64-unknown-linux-gnu.json" 2>/dev/null; echo $?)"
# A fragment (one target's assembled directory) is an input too.
mkdir -p "$TMP/frag"; rm -rf "$TMP/m"
asm "$TMP/in/amd"; mv "$TMP/m" "$TMP/frag/amd"
asm "$TMP/frag/amd" "$TMP/in/mac"
check "assemble: a fragment plus a release output" 0 "$rc" "$out" "MANIFEST"
ver
check "verify: fragment-assembled directory passes" 0 "$rc" "$out" "ok"

# --- verify refuses ---------------------------------------------------------
mutate() { # name, command run in $TMP/m, pattern
  fresh; asm "$TMP/in/amd" "$TMP/in/arm" "$TMP/in/mac"
  (cd "$TMP/m" && eval "$2") >/dev/null 2>&1
  ver
  check "verify refuses: $1" 1 "$rc" "$out" "$3"
}
mutate "a changed archive" "echo x >>lanternfish-client-$V-x86_64-unknown-linux-musl.tar.gz" "sha256"
mutate "a missing archive" "rm lanternfish-client-$V-aarch64-apple-darwin.tar.gz" "missing"
mutate "an unlisted file" "echo extra >lanternfish-client-$V-riscv64gc-unknown-linux-gnu.tar.gz" "not listed"
mutate "a hidden unlisted file" "echo extra >.hidden" "not listed"
mutate "a link in place of an archive" "mv lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz x && ln -s x lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz" "link\|not listed"
mutate "a wrong version line" "sed -i.b '1s/.*/lanternfish-release 0.0.9/' MANIFEST && rm MANIFEST.b" "version"
mutate "a dirty version line" "sed -i.b '1s/.*/lanternfish-release $V-dirty/' MANIFEST && rm MANIFEST.b" "version"
mutate "a malformed line" "printf 'zz  lanternfish-$V-aarch64-unknown-linux-gnu.tar.gz\n' >>MANIFEST" "line"
mutate "a duplicate name" "tail -1 MANIFEST >>MANIFEST" "twice"
mutate "a path in a name" "printf '%064d  ../x\n' 0 >>MANIFEST" "line"
mutate "a name of another version" "echo y >lanternfish-client-0.0.9-x86_64-unknown-linux-musl.tar.gz && printf '%s  %s\n' \$(shasum -a 256 lanternfish-client-0.0.9-x86_64-unknown-linux-musl.tar.gz) >>MANIFEST" "name"
mutate "a missing glibc floor" "python3 -I -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); del d[\"glibc_floor\"][\"lanternfish-daemon\"]; json.dump(d,open(p,\"w\"))' BUILDINFO-aarch64-unknown-linux-gnu.json && sed -i.b '/BUILDINFO-aarch64-unknown-linux-gnu/d' MANIFEST && rm MANIFEST.b && printf '%s  %s\n' \$(shasum -a 256 BUILDINFO-aarch64-unknown-linux-gnu.json) >>MANIFEST" "glibc"
rebi() { # python edit of BUILDINFO $1, then its MANIFEST line rewritten
  echo "python3 -I -c '$2' BUILDINFO-$1.json && sed -i.b '/BUILDINFO-$1/d' MANIFEST && rm MANIFEST.b && printf '%s  %s\\n' \$(shasum -a 256 BUILDINFO-$1.json) >>MANIFEST"
}
mutate "a musl client not recorded static" "$(rebi x86_64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); del d["static"]; json.dump(d,open(p,"w"))')" "static"
mutate "a static target that is not the archive's" "$(rebi x86_64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["static"]["lfrg"]="x86_64-unknown-linux-gnu"; json.dump(d,open(p,"w"))')" "static"
mutate "a client archive no BUILDINFO lists" "$(rebi aarch64-unknown-linux-gnu 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["files"]=d["files"][:1]; json.dump(d,open(p,"w"))')" "BUILDINFO"
mutate "a BUILDINFO size that disagrees" "python3 -I -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d[\"files\"][0][\"size\"]+=1; json.dump(d,open(p,\"w\"))' BUILDINFO-x86_64-unknown-linux-gnu.json && sed -i.b '/BUILDINFO-x86_64/d' MANIFEST && rm MANIFEST.b && printf '%s  %s\n' \$(shasum -a 256 BUILDINFO-x86_64-unknown-linux-gnu.json) >>MANIFEST" "size"
mutate "an archive with no BUILDINFO" "rm BUILDINFO-aarch64-apple-darwin.json && sed -i.b '/BUILDINFO-aarch64-apple-darwin/d' MANIFEST && rm MANIFEST.b" "BUILDINFO"
fresh; asm "$TMP/in/amd" "$TMP/in/mac"; rm -f "$TMP/m/MANIFEST"; ver
check "verify refuses: no MANIFEST" 1 "$rc" "$out" "MANIFEST"

# --- assemble refuses -------------------------------------------------------
fresh; linux "$TMP/in/odd" aarch64-unknown-linux-gnu arm64 "$V" fedcba9876543210fedcba9876543210fedcba98
asm "$TMP/in/amd" "$TMP/in/odd"
check "assemble refuses: two commits" 1 "$rc" "$out" "commit"
truth "assemble refused: no MANIFEST left" "$([ ! -e "$TMP/m/MANIFEST" ]; echo $?)"
fresh; linux "$TMP/in/odd" aarch64-unknown-linux-gnu arm64 0.2.0
asm "$TMP/in/amd" "$TMP/in/odd"
check "assemble refuses: two versions" 1 "$rc" "$out" "version"
fresh; linux "$TMP/in/dirty" aarch64-unknown-linux-gnu arm64 "$V-dirty"
asm "$TMP/in/dirty"
check "assemble refuses: a dirty build" 1 "$rc" "$out" "dirty"
fresh; echo x >>"$TMP/in/arm/lfrg"
asm "$TMP/in/arm"
check "assemble refuses: SHA256SUMS does not match" 1 "$rc" "$out" "SHA256SUMS"
fresh; asm "$TMP/in/amd" "$TMP/in/amd"
check "assemble refuses: one target twice" 1 "$rc" "$out" "twice"
fresh; mkdir -p "$TMP/m"; echo keep >"$TMP/m/notes.txt"
asm "$TMP/in/amd"
check "assemble refuses: a non-empty --out" 1 "$rc" "$out" "empty"
truth "assemble refused: the --out file is untouched" "$([ "$(cat "$TMP/m/notes.txt")" = keep ]; echo $?)"
fresh; out="$(bash "$RM" assemble "$TMP/in/amd" 2>&1)"; rc=$?
check "assemble refuses: no --out" 2 "$rc" "$out" "out"

# --- release-sign.sh --------------------------------------------------------
# Real ssh-keygen, throwaway Ed25519 keys made here in $TMP and removed with
# it; no real key is used or made. SSH_AUTH_SOCK is unset above, so the
# caller's agent is never reached; the one agent below is this test's own,
# on a socket in $TMP, killed on exit. The committed allowed_signers lists
# no key, so the checks that need a listed key run on a copy of the script
# in $TMP/tree whose allowed_signers lists the throwaway key.
SSHKG="$(command -v ssh-keygen)" || { echo "release-manifest-test.sh: ABORT: no ssh-keygen"; exit 2; }
K="$TMP/keys"; mkdir -p "$K"; chmod 700 "$K"
"$SSHKG" -q -t ed25519 -N '' -C throwaway-listed -f "$K/k1" </dev/null
"$SSHKG" -q -t ed25519 -N '' -C throwaway-unlisted -f "$K/k2" </dev/null
"$SSHKG" -q -t ed25519 -N 'throwaway passphrase' -C throwaway-passphrase -f "$K/k3" </dev/null
cp "$K/k1.pub" "$K/k1pub-no-ext"
cp "$K/k1" "$K/k1b"; cp "$K/k2.pub" "$K/k1b.pub"
T1="$(cut -d' ' -f1,2 "$K/k1.pub")"
mkdir -p "$TMP/tree/scripts" "$TMP/tree/ops/release"
cp "$RS" "$TMP/tree/scripts/"; cp "$ROOT/ops/release/manifest.py" "$TMP/tree/ops/release/"
TAS="$TMP/tree/ops/release/allowed_signers"
listed() { printf '# throwaway\n%s\n' "$1" >"$TAS"; }
listed "release@lanternfish.io namespaces=\"lanternfish-release,lanternfish-installer\" $T1 throwaway"
sign() { out="$(bash "$RS" "$@" 2>&1 </dev/null)"; rc=$?; }
tsign() { out="$(bash "$TMP/tree/scripts/release-sign.sh" "$@" 2>&1 </dev/null)"; rc=$?; }
nosig() { truth "sign refused ($1): no MANIFEST.sig" "$([ ! -e "$TMP/m/MANIFEST.sig" ] && [ ! -L "$TMP/m/MANIFEST.sig" ]; echo $?)"; }

fresh; asm "$TMP/in/amd" "$TMP/in/mac"
sign "$TMP/m"
check "sign refuses: no --key" 2 "$rc" "$out" "key"
nosig "no --key"
sign --key "$TMP/no-such-key" "$TMP/m"
check "sign refuses: a key path that does not exist" 2 "$rc" "$out" "key"
sign --key "$K" "$TMP/m"
check "sign refuses: a key path that is a directory" 2 "$rc" "$out" "key"
nosig "directory"
sign --key "$K/k1" "$TMP/m"
check "sign refuses: the committed allowed_signers lists no key" 1 "$rc" "$out" "not listed"
nosig "committed allowed_signers"
tsign --key "$K/k1.pub" "$TMP/m"
check "sign refuses: a .pub key (ssh-keygen would use an agent's key)" 2 "$rc" "$out" "private key"
nosig ".pub"
tsign --key "$K/k1pub-no-ext" "$TMP/m"
check "sign refuses: a public key without the .pub name" 2 "$rc" "$out" "private key"
tsign --key "$K/k2" "$TMP/m"
check "sign refuses: a private key that allowed_signers does not list" 1 "$rc" "$out" "not listed"
nosig "unlisted key"
tsign --key "$K/k3" "$TMP/m"
check "sign refuses: an unlisted passphrase key, without asking for the passphrase" 1 "$rc" "$out" "not listed"
listed "someone@example.org $T1"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: the key listed under another principal" 1 "$rc" "$out" "not listed"
listed "release@lanternfish.io namespaces=\"lanternfish-installer\" $T1"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: the key listed for another namespace only" 1 "$rc" "$out" "not listed"
nosig "other namespace"
listed "release@lanternfish.io namespaces=\"lanternfish-release,lanternfish-installer\" $T1 throwaway"
# An agent holding the listed key, reachable through SSH_AUTH_SOCK: a .pub
# is still refused (ssh-keygen -Y sign would sign with the agent's key).
AGENT_OUT="$(ssh-agent -a "$TMP/a.sock" -s </dev/null)" && eval "$AGENT_OUT" >/dev/null
trap '[ -n "${SSH_AGENT_PID:-}" ] && kill "$SSH_AGENT_PID" 2>/dev/null; rm -rf "$TMP"' EXIT
unset SSH_AUTH_SOCK
SSH_AUTH_SOCK="$TMP/a.sock" ssh-add -q "$K/k1" </dev/null 2>/dev/null
truth "the test's own agent holds the throwaway key" "$(SSH_AUTH_SOCK="$TMP/a.sock" ssh-add -l 2>/dev/null | grep -q throwaway-listed; echo $?)"
out="$(SSH_AUTH_SOCK="$TMP/a.sock" bash "$TMP/tree/scripts/release-sign.sh" --key "$K/k1.pub" "$TMP/m" 2>&1 </dev/null)"; rc=$?
check "sign refuses: a .pub key with an agent holding its private half" 2 "$rc" "$out" "private key"
nosig "agent"
tsign --key "$K/k1b" "$TMP/m"
check "sign refuses: a private key beside a .pub of another key" 1 "$rc" "$out" "sign failed"
nosig "mismatched .pub"
echo x >>"$TMP/m/lanternfish-client-$V-aarch64-apple-darwin.tar.gz"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: a directory that fails verify" 1 "$rc" "$out" "sha256"
nosig "verify"
# The signature is verified against allowed_signers after signing: a
# stand-in ssh-keygen that signs with the unlisted key is caught, and no
# MANIFEST.sig is left.
mkdir -p "$TMP/wrap"
{
  echo '#!/usr/bin/env bash'
  echo "real='$SSHKG' other='$K/k2'"
  cat <<'WRAP'
if [ "$1" = -Y ] && [ "$2" = sign ]; then
  a=("$@")
  for i in "${!a[@]}"; do [ "${a[$i]}" = -f ] && a[$((i + 1))]="$other"; done
  exec "$real" "${a[@]}"
fi
exec "$real" "$@"
WRAP
} >"$TMP/wrap/ssh-keygen"
chmod +x "$TMP/wrap/ssh-keygen"
fresh; asm "$TMP/in/amd" "$TMP/in/mac"
out="$(PATH="$TMP/wrap:$PATH" bash "$TMP/tree/scripts/release-sign.sh" --key "$K/k1" "$TMP/m" 2>&1 </dev/null)"; rc=$?
check "sign refuses: a signature that does not verify against allowed_signers" 1 "$rc" "$out" "verify"
nosig "post-sign verify"
tsign --key "$K/k1" "$TMP/m"
check "sign: a listed key signs a verified directory" 0 "$rc" "$out" "MANIFEST.sig"
# The release maintainer's documented step: the committed file plus one key line signs
# (re-read N-M1: the committed file must stay readable).
cp "$TMP/m/MANIFEST.sig" "$TMP/sig.keep"; rm -f "$TMP/m/MANIFEST.sig"
{ cat "$ROOT/ops/release/allowed_signers"; echo "release@lanternfish.io namespaces=\"lanternfish-release,lanternfish-installer\" $T1 throwaway"; } >"$TAS"
tsign --key "$K/k1" "$TMP/m"
check "sign: the committed allowed_signers plus the maintainer's one line signs" 0 "$rc" "$out" "MANIFEST.sig"
mv "$TMP/sig.keep" "$TMP/m/MANIFEST.sig"
truth "sign: MANIFEST.sig verifies (principal release@lanternfish.io, namespace lanternfish-release)" \
  "$("$SSHKG" -Y verify -f "$TAS" -I release@lanternfish.io -n lanternfish-release -s "$TMP/m/MANIFEST.sig" <"$TMP/m/MANIFEST" >/dev/null 2>&1; echo $?)"
truth "sign: the signature does not pass under the installer namespace" \
  "$(! "$SSHKG" -Y verify -f "$TAS" -I release@lanternfish.io -n lanternfish-installer -s "$TMP/m/MANIFEST.sig" <"$TMP/m/MANIFEST" >/dev/null 2>&1; echo $?)"
ver
check "verify: MANIFEST.sig is allowed beside the MANIFEST" 0 "$rc" "$out" "ok"
tsign --key "$K/k1" "$TMP/m"
check "sign refuses: a MANIFEST.sig already there" 1 "$rc" "$out" "already"
truth "release-sign.sh unsets SSH_AUTH_SOCK before any ssh-keygen" "$(grep -q '^unset SSH_AUTH_SOCK' "$RS"; echo $?)"

echo "release-manifest-test.sh: $CHECKS checks, $FAILS failed"
[ "$FAILS" = 0 ]

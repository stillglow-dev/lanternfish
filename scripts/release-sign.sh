#!/usr/bin/env bash
# Sign a release MANIFEST with the release key (R127; docs/design/
# design notes, not published: SSH signatures, principal release@lanternfish.io,
# namespace lanternfish-release):
#
#   scripts/release-sign.sh --key PATH DIR
#   scripts/release-sign.sh --key PATH --installer FILE
#
# The first form signs DIR/MANIFEST in the namespace lanternfish-release
# and writes DIR/MANIFEST.sig. The second signs a filled installer
# (scripts/release-installer.sh) in the namespace lanternfish-installer
# and writes FILE.sig: a script signature can never pass as a manifest
# signature, or the reverse. scripts/release-finish.sh runs both.
#
# It signs only with a key the repository names. It refuses, and signs
# nothing, unless:
#   - PATH is an OpenSSH private key file (an Ed25519 key, or an
#     ed25519-sk handle for a hardware key). A public key is refused, by
#     its content and not its name: given one, ssh-keygen -Y sign would
#     sign with whatever agent key matches it. SSH_AUTH_SOCK is unset, so
#     no agent is ever asked;
#   - the key's public half (read from the file, with no passphrase) is
#     listed in ops/release/allowed_signers for release@lanternfish.io and
#     the namespace signed in. That file is committed with no key until
#     the release maintainer adds theirs, so until then this always refuses;
#   - DIR is an assembled release directory (scripts/release-manifest.sh)
#     that verifies, with no MANIFEST.sig yet; or FILE is a regular file
#     (not a link) with no FILE.sig yet.
# The signature is made on a copy in a temporary directory and checked
# with ssh-keygen -Y verify against ops/release/allowed_signers; only a
# signature that verifies is written to DIR/MANIFEST.sig. Nothing here
# makes or stores a key. Anyone checks it with the published line
# (design notes, not published):
#
#   ssh-keygen -Y verify -f allowed_signers -I release@lanternfish.io \
#     -n lanternfish-release -s MANIFEST.sig < MANIFEST
#   (and -n lanternfish-installer -s install.sh.sig < install.sh)
set -euo pipefail
unset SSH_AUTH_SOCK SSH_AGENT_PID
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
AS="$ROOT/ops/release/allowed_signers"
PRINCIPAL=release@lanternfish.io NS=lanternfish-release
KEY="" DIR="" INSTALLER=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --key) [[ $# -ge 2 ]] || { echo "release-sign.sh: --key needs a path" >&2; exit 2; }; KEY="$2"; shift ;;
    --installer) [[ $# -ge 2 ]] || { echo "release-sign.sh: --installer needs a file" >&2; exit 2; }; INSTALLER="$2"; shift ;;
    -h|--help) awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; exit 0 ;;
    -*) echo "release-sign.sh: unknown argument $1" >&2; exit 2 ;;
    *) [[ -z "$DIR" ]] || { echo "release-sign.sh: one DIR only" >&2; exit 2; }; DIR="$1" ;;
  esac
  shift
done
[[ -n "$KEY" ]] || { echo "release-sign.sh: no --key: signing needs the release key's path; nothing signed" >&2; exit 2; }
[[ -f "$KEY" && -r "$KEY" ]] || { echo "release-sign.sh: --key $KEY is not a readable file; nothing signed" >&2; exit 2; }
[[ -z "$DIR" || -z "$INSTALLER" ]] || { echo "release-sign.sh: a DIR or --installer FILE, not both; nothing signed" >&2; exit 2; }
[[ -n "$DIR" || -n "$INSTALLER" ]] || { echo "release-sign.sh: no DIR; nothing signed" >&2; exit 2; }
if [[ -n "$INSTALLER" ]]; then
  NS=lanternfish-installer
  [[ -f "$INSTALLER" && ! -L "$INSTALLER" ]] ||
    { echo "release-sign.sh: --installer $INSTALLER is not a regular file; nothing signed" >&2; exit 2; }
fi

# The key: an OpenSSH private key file (exit 2 if not), and its public
# half listed for the principal and namespace (exit 1 if not).
python3 -I - "$KEY" "$AS" "$PRINCIPAL" "$NS" <<'PY' || exit $?
import base64, binascii, hashlib, struct, sys

key, allowed, principal, ns = sys.argv[1:5]


def die(code, msg):
    print(f"release-sign.sh: {msg}; nothing signed", file=sys.stderr)
    sys.exit(code)


try:
    with open(key, "rb") as f:
        text = f.read(1 << 20).decode("ascii")
except (OSError, UnicodeDecodeError):
    text = ""
lines = text.strip().splitlines()
if len(lines) < 3 or lines[0] != "-----BEGIN OPENSSH PRIVATE KEY-----" \
        or lines[-1] != "-----END OPENSSH PRIVATE KEY-----":
    die(2, f"--key {key} is not an OpenSSH private key file "
           "(given a public key, ssh-keygen would sign with an agent's key)")


class Bad(Exception):
    pass


def parse(raw):
    magic = b"openssh-key-v1\0"
    if not raw.startswith(magic):
        raise Bad
    pos = len(magic)

    def string():
        nonlocal pos
        if pos + 4 > len(raw):
            raise Bad
        (n,) = struct.unpack(">I", raw[pos:pos + 4])
        if pos + 4 + n > len(raw):
            raise Bad
        s = raw[pos + 4:pos + 4 + n]
        pos += 4 + n
        return s

    string(); string(); string()  # cipher, kdf, kdf options
    if pos + 4 > len(raw):
        raise Bad
    (nkeys,) = struct.unpack(">I", raw[pos:pos + 4])
    pos += 4
    if nkeys != 1:
        raise Bad
    return string()


try:
    pub = parse(base64.b64decode("".join(lines[1:-1]), validate=True))
except (Bad, binascii.Error, ValueError):
    die(2, f"--key {key} is not a readable OpenSSH private key file")
fpr = "SHA256:" + base64.b64encode(hashlib.sha256(pub).digest()).decode().rstrip("=")

try:
    with open(allowed, encoding="ascii") as f:
        entries = f.read().splitlines()
except (OSError, UnicodeDecodeError):
    die(1, f"cannot read {allowed}")
found = False
for line in entries:
    tok = line.split()
    if not tok or tok[0].startswith("#") or principal not in tok[0].split(","):
        continue
    for i in range(1, len(tok) - 1):
        try:
            blob = base64.b64decode(tok[i + 1], validate=True)
        except (binascii.Error, ValueError):
            continue
        if blob != pub:
            continue
        opts = [o.lower() for o in tok[1:i]]
        if any("cert-authority" in o for o in opts):
            continue
        nsopt = [o for o in tok[1:i] if o.lower().startswith("namespaces=")]
        if nsopt and ns not in nsopt[0].split("=", 1)[1].strip('"').split(","):
            continue
        found = True
if not found:
    die(1, f"key {fpr} is not listed in {allowed} for {principal}, namespace {ns} "
           "(the release maintainer adds the release key there)")
print(f"release-sign.sh: key {fpr} is listed for {principal}")
PY

if [[ -n "$INSTALLER" ]]; then
  SRC="$INSTALLER"
else
  SRC="$DIR/MANIFEST"
fi
[[ ! -e "$SRC.sig" && ! -L "$SRC.sig" ]] ||
  { echo "release-sign.sh: $SRC.sig is already there; nothing signed" >&2; exit 1; }
if [[ -z "$INSTALLER" ]]; then
  # Only a complete release is signed (a fragment, a partial release or an
  # offline hand-over with image archives is not).
  python3 -I "$ROOT/ops/release/manifest.py" verify --complete "$DIR" ||
    { echo "release-sign.sh: $DIR is not a complete, verified release; nothing signed" >&2; exit 1; }
fi

# Sign a copy, check the signature against allowed_signers, and only then
# write SRC.sig (never over an existing one).
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
cp "$SRC" "$T/signed"
ssh-keygen -Y sign -f "$KEY" -n "$NS" "$T/signed" ||
  { echo "release-sign.sh: ssh-keygen -Y sign failed; nothing signed" >&2; exit 1; }
cmp -s "$T/signed" "$SRC" ||
  { echo "release-sign.sh: $SRC changed while signing; nothing signed" >&2; exit 1; }
ssh-keygen -Y verify -f "$AS" -I "$PRINCIPAL" -n "$NS" -s "$T/signed.sig" <"$SRC" ||
  { echo "release-sign.sh: the new signature does not verify against $AS; nothing signed" >&2; exit 1; }
(set -C; cat "$T/signed.sig" >"$SRC.sig") ||
  { echo "release-sign.sh: could not write $SRC.sig" >&2; exit 1; }
echo "release-sign.sh: wrote $SRC.sig (principal $PRINCIPAL, namespace $NS; verified)"

#!/usr/bin/env bash
# Fill the site installer's template for one release:
#
#   scripts/release-installer.sh --version X.Y.Z --out FILE
#       [--allowed-signers FILE]   (default ops/release/allowed_signers)
#       [--binaries "NAME..."]     (default "lfrg")
#       [--base-url URL]           (default the GitHub release download URL
#                                   https://github.com/stillglow-dev/lanternfish/releases/download/vX.Y.Z)
#
# Reads ops/install/install.sh.in and writes FILE with its five release
# values filled: the version, the artifact base URL, the release public
# keys, their SHA-256 fingerprints and the client binary names. Nothing
# else in the script changes, and the filled script has no switch of any
# kind: --base-url only changes the value written (a mirror, or a test
# server); a filled script for a release uses the default.
#
# The keys are the lines of the allowed_signers file (the file
# scripts/release-sign.sh signs against): one or two (a primary and a
# backup), each `release@lanternfish.io namespaces="...lanternfish-release..."
# ssh-ed25519 AAAA...` (or an sk-ssh-ed25519@openssh.com hardware key). The
# fingerprints are computed here from the keys, never taken as input.
#
# It refuses, and writes nothing, when: the version is not X.Y.Z; a key
# line names another principal, lacks the lanternfish-release namespace,
# carries any other option, is of another key type or does not decode;
# there is no key, more than two, or one twice; a binary name is not a
# plain file name; the base URL is not https:// with plain URL
# characters; FILE exists; a placeholder is left; or `sh -n` refuses the
# result. Exit 2 for a bad argument, 1 for a refusal.
set -euo pipefail
unset CDPATH # with it, cd can go elsewhere, and prints where it went
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
TPL="$ROOT/ops/install/install.sh.in"
VERSION="" OUT="" AS="$ROOT/ops/release/allowed_signers" BINARIES="lfrg" BINARIES_SET=0 BASE=""
die2() { echo "release-installer.sh: $*" >&2; exit 2; }
while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) [[ $# -ge 2 ]] || die2 "--version needs X.Y.Z"; VERSION="$2"; shift ;;
    --out) [[ $# -ge 2 ]] || die2 "--out needs a file"; OUT="$2"; shift ;;
    --allowed-signers) [[ $# -ge 2 ]] || die2 "--allowed-signers needs a file"; AS="$2"; shift ;;
    --binaries) [[ $# -ge 2 ]] || die2 "--binaries needs names"; BINARIES="$2"; BINARIES_SET=1; shift ;;
    --base-url) [[ $# -ge 2 ]] || die2 "--base-url needs a URL"; BASE="$2"; shift ;;
    -h|--help) awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; exit 0 ;;
    *) die2 "unknown argument: $1 (see --help)" ;;
  esac
  shift
done
[[ -n "$VERSION" ]] || die2 "no --version (X.Y.Z)"
[[ -n "$OUT" ]] || die2 "no --out FILE"
[[ "$BINARIES_SET" == 0 || -n "$BINARIES" ]] || die2 "--binaries: no binary name"
exec python3 -I - "$TPL" "$VERSION" "$OUT" "$AS" "$BINARIES" "$BASE" <<'PY'
import base64, binascii, hashlib, os, re, struct, subprocess, sys, tempfile

tpl, version, out, allowed, binaries, base = sys.argv[1:7]
PRINCIPAL = "release@lanternfish.io"
NAMESPACE = "lanternfish-release"
TYPES = ("ssh-ed25519", "sk-ssh-ed25519@openssh.com")
REPO_URL = "https://github.com/stillglow-dev/lanternfish/releases/download"


def die(code, msg):
    print("release-installer.sh: %s; nothing written" % msg, file=sys.stderr)
    sys.exit(code)


if not re.fullmatch(r"(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})", version):
    die(2, "the version must be X.Y.Z (digits only, no -dirty, no v): %r" % version)
names = binaries.split()
if not names:
    die(2, "no binary name")
for n in names:
    if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9._-]{0,63}", n):
        die(2, "bad binary name %r (a plain file name)" % n)
if len(set(names)) != len(names):
    die(2, "a binary name is given twice")
if not base:
    base = "%s/v%s" % (REPO_URL, version)
if not base.startswith("https://"):
    die(2, "the base URL must be https://: %r" % base)
if not re.fullmatch(r"https://[A-Za-z0-9._~:/-]+", base) or base.endswith("/") or len(base) > 512:
    die(2, "the base URL holds unexpected characters or ends in /: %r" % base)


def fields(line):
    """Whitespace-separated fields; double quotes group (allowed_signers)."""
    out, cur, q, any_ = [], "", False, False
    for c in line:
        if c == '"':
            q = not q
            cur += c
            any_ = True
        elif c in " \t" and not q:
            if any_:
                out.append(cur)
            cur, any_ = "", False
        else:
            cur += c
            any_ = True
    if q:
        raise ValueError("unbalanced quote")
    if any_:
        out.append(cur)
    return out


def sshstr(b, i):
    if i + 4 > len(b):
        raise ValueError("short")
    (n,) = struct.unpack(">I", b[i:i + 4])
    if i + 4 + n > len(b):
        raise ValueError("short")
    return b[i + 4:i + 4 + n], i + 4 + n


def check_blob(kt, b64):
    try:
        blob = base64.b64decode(b64, validate=True)
    except (binascii.Error, ValueError):
        raise ValueError("the key is not base64")
    t, i = sshstr(blob, 0)
    if t.decode("ascii", "replace") != kt:
        raise ValueError("the key's blob is not %s" % kt)
    k, i = sshstr(blob, i)
    if len(k) != 32:
        raise ValueError("not a 32-byte Ed25519 key")
    if kt == TYPES[1]:
        app, i = sshstr(blob, i)
        if not app:
            raise ValueError("no application in the hardware key")
    if i != len(blob):
        raise ValueError("trailing bytes in the key")
    if base64.b64encode(blob).decode() != b64:
        raise ValueError("the key is not in canonical base64")
    return "SHA256:" + base64.b64encode(hashlib.sha256(blob).digest()).decode().rstrip("=")


try:
    with open(allowed, encoding="ascii") as f:
        lines = f.read(1 << 16).splitlines()
except (OSError, UnicodeDecodeError) as e:
    die(1, "cannot read %s: %s" % (allowed, e))
keys = []
for n, line in enumerate(lines, 1):
    s = line.strip()
    if not s or s.startswith("#"):
        continue
    where = "%s line %d" % (allowed, n)
    try:
        fs = fields(s)
    except ValueError as e:
        die(1, "%s: %s" % (where, e))
    if len(fs) < 3:
        die(1, "%s: not `principal options key-type key`" % where)
    if fs[0] != PRINCIPAL:
        die(1, "%s: the principal must be %s alone, not %r" % (where, PRINCIPAL, fs[0]))
    if fs[1] in TYPES or fs[1].startswith("ssh-") or fs[1].startswith("sk-") or fs[1].startswith("ecdsa-"):
        die(1, "%s: no namespaces option (it must list %s)" % (where, NAMESPACE))
    opts = re.findall(r'(?:[^,"]|"[^"]*")+', fs[1])
    if ",".join(opts) != fs[1]:
        die(1, "%s: cannot read the options %r" % (where, fs[1]))
    ns = None
    for o in opts:
        m = re.fullmatch(r'namespaces="([A-Za-z0-9.,_-]*)"', o)
        if not m:
            die(1, "%s: the option %r is not allowed (only namespaces=\"...\")" % (where, o))
        ns = m.group(1).split(",")
    if ns is None or NAMESPACE not in ns:
        die(1, "%s: the namespaces option must list %s" % (where, NAMESPACE))
    kt = fs[2]
    if kt not in TYPES:
        die(1, "%s: key type %r is refused (%s only)" % (where, kt, " or ".join(TYPES)))
    if len(fs) < 4:
        die(1, "%s: no key" % where)
    try:
        fpr = check_blob(kt, fs[3])
    except ValueError as e:
        die(1, "%s: bad key: %s" % (where, e))
    keys.append((kt + " " + fs[3], fpr))
if not keys:
    die(1, "no release key in %s (it holds comments only)" % allowed)
if len(keys) > 2:
    die(1, "%s lists %d keys; at most two (a primary and a backup)" % (allowed, len(keys)))
if len({k for k, _ in keys}) != len(keys):
    die(1, "%s lists the same key twice" % allowed)

values = {
    "LF_VERSION": ("@@VERSION@@", version),
    "LF_BASE_URL": ("@@ARTIFACT_BASE_URL@@", base),
    "LF_PUBKEYS": ("@@RELEASE_PUBLIC_KEYS@@", ",".join(k for k, _ in keys)),
    "LF_PUBKEY_FPRS": ("@@RELEASE_KEY_FINGERPRINTS@@", " ".join(f for _, f in keys)),
    "LF_BINARIES": ("@@CLIENT_BINARIES@@", " ".join(names)),
}
try:
    with open(tpl, encoding="utf-8") as f:
        text = f.read()
except OSError as e:
    die(1, "cannot read the template %s: %s" % (tpl, e))
for var, (ph, val) in values.items():
    if "'" in val or "\n" in val or "@@" in val:
        die(1, "the value of %s holds a quote, a newline or @@" % var)
    line = "  %s='%s'\n" % (var, ph)
    if text.count(line) != 1:
        die(1, "the template does not hold the line %r exactly once" % line.strip())
    text = text.replace(line, "  %s='%s'\n" % (var, val))
if "@@" in text:
    die(1, "a placeholder is left in the filled script")
if os.path.lexists(out):
    die(1, "%s exists" % out)
d = os.path.dirname(os.path.abspath(out))
fd, tmp = tempfile.mkstemp(prefix=".install.sh.", dir=d)
try:
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(text)
    os.chmod(tmp, 0o644)
    r = subprocess.run(["/bin/sh", "-n", tmp], capture_output=True, text=True)
    if r.returncode != 0:
        die(1, "/bin/sh -n refuses the filled script: %s" % r.stderr.strip())
    if os.path.lexists(out):
        die(1, "%s exists" % out)
    os.rename(tmp, out)
    tmp = None
finally:
    if tmp is not None and os.path.lexists(tmp):
        os.unlink(tmp)
print("release-installer.sh: %s" % out)
print("  version       %s" % version)
print("  artifacts     %s" % base)
for k, f in keys:
    print("  key           %s (%s...)" % (f, k[:32]))
print("  binaries      %s" % " ".join(names))
print("  sha256        %s" % hashlib.sha256(text.encode()).hexdigest())
PY

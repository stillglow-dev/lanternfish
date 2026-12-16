"""The Debian base the image is built on, checked at release time (design
notes, not published):

    docker buildx imagetools inspect --raw REF >FILE
    python3 -I ops/release/check-base-index.py REF FILE

REF is ops/release/runtime.digest (NAME@sha256:<64 hex>). FILE must be
the raw bytes the registry serves for it: they must hash to REF's digest
(so this is the document the digest names), be an image index (OCI) or a
manifest list (Docker), and list an image manifest for linux/amd64 and
one for linux/arm64 (variant v8 or none). `install.sh --try` builds on
this digest for the engine's architecture, and the image facts it checks
afterwards cannot tell a single-architecture base: the image's platform
is what --platform asked for. A single-architecture digest, or an index
without both, fails here. Attestation entries (unknown/unknown) and other
platforms are ignored.

Exit 0 and one line per platform found; 1 with the reason on stderr; 2
for a bad argument.
"""
import hashlib
import json
import re
import sys

INDEX = {"application/vnd.oci.image.index.v1+json",
         "application/vnd.docker.distribution.manifest.list.v2+json"}
IMAGE = {"application/vnd.oci.image.manifest.v1+json",
         "application/vnd.docker.distribution.manifest.v2+json"}
WANT = {"linux/amd64": {None}, "linux/arm64": {None, "v8"}}


def fail(msg):
    print(f"check-base-index: REFUSED: {msg}", file=sys.stderr)
    sys.exit(1)


def main():
    if len(sys.argv) != 3:
        print("usage: check-base-index.py NAME@sha256:<hex> RAW-FILE", file=sys.stderr)
        sys.exit(2)
    ref, path = sys.argv[1], sys.argv[2]
    m = re.fullmatch(r"[a-z0-9][a-z0-9._/-]*(:[A-Za-z0-9._-]+)?@(sha256:[0-9a-f]{64})", ref)
    if not m:
        print(f"check-base-index: {ref} is not NAME[:TAG]@sha256:<64 hex>", file=sys.stderr)
        sys.exit(2)
    digest = m.group(2)
    with open(path, "rb") as f:
        raw = f.read()
    got = "sha256:" + hashlib.sha256(raw).hexdigest()
    if got != digest:
        fail(f"the bytes read for {ref} do not hash to its digest (they hash to {got})")
    try:
        doc = json.loads(raw)
    except ValueError as e:
        fail(f"{ref}: not JSON ({e})")
    mt = doc.get("mediaType") if isinstance(doc, dict) else None
    if mt not in INDEX or not isinstance(doc.get("manifests"), list):
        fail(f"{ref} is not an index (its media type is {mt!r}): a single-architecture base "
             "cannot serve both linux/amd64 and linux/arm64")
    found = {}
    for e in doc["manifests"]:
        if not isinstance(e, dict) or e.get("mediaType") not in IMAGE:
            continue
        p = e.get("platform") or {}
        key = f"{p.get('os')}/{p.get('architecture')}"
        if key in WANT and p.get("variant") in WANT[key] and \
                re.fullmatch(r"sha256:[0-9a-f]{64}", str(e.get("digest", ""))):
            found.setdefault(key, e["digest"])
    missing = [k for k in WANT if k not in found]
    if missing:
        fail(f"{ref}: the index lists no image for {', '.join(missing)}")
    for k in WANT:
        print(f"check-base-index: {ref}: {k} {found[k]}")


if __name__ == "__main__":
    main()

"""Give a `docker save` archive the name it is published under
(scripts/release.sh):

    docker save FROM | python3 -I ops/release/image-name.py FROM TO >OUT.tar

A foreign or CI build is loaded locally under a name of its own
(lanternfish/daemon:<version>-amd64), so that it never moves the local
engine's lanternfish/daemon:<version>. The archive a site loads must
name exactly lanternfish/daemon:<version>, the image the quick start
runs. Renaming in the file, not in the engine, gives that without a
`docker tag` ever touching the local store.

A name is held in three files at the top of the archive, none of them
content-addressed: manifest.json (RepoTags; the classic store reads it),
index.json (the containerd store reads its io.containerd.image.name and
org.opencontainers.image.ref.name annotations) and, from a classic
store, repositories. Each must name exactly FROM, for exactly one
image; each is rewritten to TO. Every other member is copied byte for
byte, in order, so every blob, the image ID (the config digest) and the
layers are unchanged. Refused (exit 1, one line on stderr): another
name, a second image or tag, a missing manifest.json, a special file
twice, a top-level file this script does not know (oci-layout and a
legacy <id>.json config are copied), a path with "..", a JSON file over
16 MiB. The output is a plain tar; the same input gives the same bytes.
The caller checks the result with ops/release/archive-facts.py.
"""

import io
import json
import posixpath
import re
import sys
import tarfile

MAX_JSON = 16 << 20
NAME = re.compile(r"^[a-z0-9][a-z0-9._/-]*:[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$")
LEGACY_CONFIG = re.compile(r"^[0-9a-f]{64}\.json$")


def die(msg):
    print("image-name: " + msg, file=sys.stderr)
    sys.exit(1)


def full_name(name):
    """The containerd form of a Docker Hub name: docker.io/<repo>:<tag>."""
    first = name.split("/", 1)[0]
    if "/" in name and ("." in first or ":" in first or first == "localhost"):
        return name
    return "docker.io/" + (name if "/" in name else "library/" + name)


def dumps(doc):
    return json.dumps(doc, separators=(",", ":")).encode()


def manifest_json(doc, old, new):
    if not isinstance(doc, list) or len(doc) != 1 or not isinstance(doc[0], dict):
        die("manifest.json does not hold exactly one image")
    tags = doc[0].get("RepoTags")
    if tags != [old]:
        die("manifest.json names %s, not exactly %s" % (tags, old))
    doc[0]["RepoTags"] = [new]
    return doc


def index_json(doc, old, new):
    ms = doc.get("manifests") if isinstance(doc, dict) else None
    if not isinstance(ms, list) or len(ms) != 1 or not isinstance(ms[0], dict):
        die("index.json does not hold exactly one image")
    ann = ms[0].get("annotations")
    if not isinstance(ann, dict) or ann.get("io.containerd.image.name") != full_name(old):
        die("index.json names %r, not %s" % (ann.get("io.containerd.image.name") if isinstance(ann, dict) else None, full_name(old)))
    ann["io.containerd.image.name"] = full_name(new)
    ref = ann.get("org.opencontainers.image.ref.name")
    forms = {old: new, full_name(old): full_name(new), old.rpartition(":")[2]: new.rpartition(":")[2]}
    if ref is not None:
        if ref not in forms:
            die("index.json's ref.name is %r, not a form of %s" % (ref, old))
        ann["org.opencontainers.image.ref.name"] = forms[ref]
    return doc


def repositories(doc, old, new):
    repo, _, tag = old.rpartition(":")
    if not isinstance(doc, dict) or list(doc) != [repo] or not isinstance(doc[repo], dict) or list(doc[repo]) != [tag]:
        die("repositories does not map exactly %s" % old)
    nrepo, _, ntag = new.rpartition(":")
    return {nrepo: {ntag: doc[repo][tag]}}


SPECIAL = {"manifest.json": manifest_json, "index.json": index_json, "repositories": repositories}


def main():
    if len(sys.argv) != 3:
        print("usage: image-name.py FROM TO <saved.tar >renamed.tar", file=sys.stderr)
        sys.exit(2)
    old, new = sys.argv[1:3]
    for n in (old, new):
        if not NAME.match(n):
            die("%r is not a repository:tag name" % n)
    seen = set()
    try:
        inp = tarfile.open(fileobj=sys.stdin.buffer, mode="r|*")
        out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|", format=tarfile.PAX_FORMAT)
        for m in inp:
            if ".." in m.name.split("/"):
                die("member %r has a '..' in its path" % m.name)
            n = posixpath.normpath("/" + m.name).lstrip("/")
            if n in SPECIAL:
                if n in seen:
                    die("%s appears twice in the archive" % n)
                seen.add(n)
                if not m.isfile():
                    die("%s is not a regular file" % n)
                if m.size > MAX_JSON:
                    die("%s is %d bytes, over %d" % (n, m.size, MAX_JSON))
                try:
                    doc = json.loads(inp.extractfile(m).read())
                except ValueError as e:
                    die("%s is not JSON: %s" % (n, e))
                data = dumps(SPECIAL[n](doc, old, new))
                m.size = len(data)
                out.addfile(m, io.BytesIO(data))
                continue
            if "/" not in n and not m.isdir() and n != "oci-layout" and not LEGACY_CONFIG.match(n):
                die("the archive holds %r at its top, which this script does not know" % n)
            out.addfile(m, inp.extractfile(m) if m.isfile() else None)
        if "manifest.json" not in seen:
            die("the archive has no manifest.json")
        out.close()
        inp.close()
    except (tarfile.TarError, EOFError, OSError) as e:
        die("unreadable archive: %s" % e)


main()

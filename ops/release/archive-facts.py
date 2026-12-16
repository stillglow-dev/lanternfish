"""What an image archive (`docker save`, gzipped or not) holds for one
name, read without loading it (scripts/release.sh, R63):

    python3 -I ops/release/archive-facts.py ARCHIVE NAME OUT

The archive must hold exactly one image (one manifest.json entry), and
that image must carry NAME among its RepoTags: a second image, even one
of another name, is refused, so the platform and the binary read below
are NAME's and no other's. Prints "name NAME" and "platform <os>/<arch>"
(from that image's config), and writes the first 64 bytes of
usr/local/bin/lanternfish-daemon to OUT (for ops/release/elf-arch.sh), as
the image's filesystem has it: the layers are applied in order, and a
whiteout (.wh.<name>) or an opaque directory (.wh..wh..opq) in a later
layer removes what earlier layers put there. Member names are normalised
("./", "//", "x/./y"; posixpath.normpath). Refused when it cannot
tell: the path, or a directory above it, made a link or anything but a
regular file or directory; a whiteout and a file for the same path in
one layer; the daemon twice in one layer; a manifest, config or layer
name held twice in the archive; any member path with "..". Exit 1 with one line on stderr for every refusal and for any
unreadable archive, blob or JSON (never a traceback). Layers may be
plain or gzip tar (docker save writes plain). Nothing is extracted to
disk; manifest and config blobs over 16 MiB are refused.
"""
import json
import posixpath
import sys
import tarfile
import zlib

DAEMON = "usr/local/bin/lanternfish-daemon"
PARTS = DAEMON.split("/")
ANCESTORS = ["/".join(PARTS[:i]) for i in range(1, len(PARTS))]  # usr, usr/local, usr/local/bin
MAX_JSON = 16 << 20


def die(msg):
    print("archive-facts: " + msg, file=sys.stderr)
    sys.exit(1)


def clean(name):
    """A member's path as the filesystem sees it: "./", "//" and "x/./y"
    normalised (posixpath.normpath), leading "/" dropped. A ".." anywhere
    is refused: where it lands cannot be told from the name alone."""
    if ".." in name.split("/"):
        die("member %r has a '..' in its path: cannot tell where it lands" % name)
    n = posixpath.normpath("/" + name).lstrip("/")
    return n


def layer_effect(lt):
    """What one layer does to DAEMON: (removes_lower, head or None).

    removes_lower: a whiteout of the path or of a directory above it, or an
    opaque marker in a directory above it, hides what lower layers had.
    head: the first 64 bytes when the layer itself holds the file.
    """
    removes = False
    head = None
    wh_daemon = False
    held = False
    for m in lt:
        n = clean(m.name)
        d, _, base = n.rpartition("/")
        if base.startswith(".wh."):
            if base == ".wh..wh..opq":
                if d in ANCESTORS or d == "":
                    removes = True
                continue
            target = (d + "/" if d else "") + base[4:]
            if target == DAEMON or target in ANCESTORS:
                if target == DAEMON:
                    if head is not None:
                        die("one layer both deletes and holds %s: cannot tell" % DAEMON)
                    wh_daemon = True
                removes = True
            continue
        if n in ANCESTORS and not m.isdir():
            die("%s is not a directory in a layer (%s): cannot tell where the daemon is" % (n, "a link" if m.issym() or m.islnk() else "a file"))
        if n == DAEMON:
            # Twice in one layer: tar extraction would keep the last, but
            # which one a runtime applies is not ours to guess (L-2).
            if held:
                die("%s appears twice in one layer: cannot tell which copy is the image's" % DAEMON)
            held = True
            if wh_daemon:
                die("one layer both deletes and holds %s: cannot tell" % DAEMON)
            if not m.isfile():
                die("%s is not a regular file in a layer (a link?): cannot tell which binary runs" % DAEMON)
            f = lt.extractfile(m)
            head = f.read(64) if f else None
    return removes, head


def main():
    if len(sys.argv) != 4:
        print("usage: archive-facts.py ARCHIVE NAME OUT", file=sys.stderr)
        sys.exit(2)
    archive, want, out_path = sys.argv[1:4]
    try:
        outer = tarfile.open(archive, "r:*")
    except (OSError, tarfile.TarError, EOFError, zlib.error) as e:
        die("cannot open %s: %s" % (archive, e))
    with outer:
        # Members by normalised name (L-1); a name held twice is refused
        # when it is read (L-2): which copy docker load takes is not ours
        # to guess.
        index = {}
        for m in outer.getmembers():
            index.setdefault(clean(m.name), []).append(m)

        def blob(name, what):
            found = index.get(clean(name)) if name else None
            if not found:
                die("no %s %r in the archive" % (what, name))
            if len(found) > 1:
                die("%s %r appears %d times in the archive: cannot tell which is read" % (what, name, len(found)))
            m = found[0]
            if not m.isfile():
                die("%s %r is not a regular file" % (what, name))
            return m

        def json_blob(name, what):
            m = blob(name, what)
            if m.size > MAX_JSON:
                die("%s %r is %d bytes, over %d" % (what, name, m.size, MAX_JSON))
            try:
                return json.loads(outer.extractfile(m).read())
            except ValueError as e:
                die("%s %r is not JSON: %s" % (what, name, e))

        manifest = json_blob("manifest.json", "manifest")
        if not isinstance(manifest, list) or not manifest:
            die("manifest.json lists no image")
        if not all(isinstance(e, dict) for e in manifest):
            die("manifest.json entries are not objects")
        named = [e for e in manifest if want in (e.get("RepoTags") or [])]
        if len(manifest) != 1:
            tags = [t for e in manifest for t in (e.get("RepoTags") or ["<untagged>"])]
            die("the archive holds %d images (%s), not one: which is %s cannot be trusted" % (len(manifest), ", ".join(tags), want))
        if len(named) != 1:
            die("the archive's image does not load as %s (it is %s)" % (want, ", ".join(manifest[0].get("RepoTags") or ["untagged"])))
        entry = named[0]
        cfg = json_blob(entry.get("Config") or "", "config blob")
        if not isinstance(cfg, dict):
            die("the config blob is not an object")
        layers = entry.get("Layers") or []
        if not isinstance(layers, list) or not layers:
            die("the image lists no layers")
        head = None
        for layer in layers:
            m = blob(layer, "layer blob")
            try:
                with tarfile.open(fileobj=outer.extractfile(m), mode="r:*") as lt:
                    removes, h = layer_effect(lt)
            except (tarfile.TarError, EOFError, zlib.error, OSError) as e:
                die("layer %s is not a tar (zstd?): %s" % (layer, e))
            if removes:
                head = None
            if h is not None:
                head = h
        if head is None:
            die("no %s in the image's filesystem (absent, or deleted by a later layer)" % DAEMON)
        print("name " + want)
        print("platform %s/%s" % (cfg.get("os", "?"), cfg.get("architecture", "?")))
        with open(out_path, "wb") as out:
            out.write(head)


try:
    main()
except (tarfile.TarError, EOFError, zlib.error, OSError) as e:
    die("unreadable archive: %s" % e)

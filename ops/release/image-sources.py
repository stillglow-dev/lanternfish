"""The Debian packages in a lanternfish image, and their sources, for a
release (design notes, not published). Run through
scripts/release-image-sources.sh:

    python3 -I ops/release/image-sources.py list ARCHIVE...
    python3 -I ops/release/image-sources.py collect --version V --out DIR
        [--cache DIR] [--offline] [--epoch N] ARCHIVE...

The image redistributes Debian packages (git and its libraries, the base
system), several of them under the GPL. This lists every one, from the
image itself, and collects the exact source of each.

ARCHIVE is an image archive (`docker save`, gzipped or not; the release's
lanternfish-daemon-<v>-<arch>.tar.gz). It is read without loading it:
exactly one image (manifest.json); its layers applied in order, whiteouts
(.wh.<name>) and opaque directories (.wh..wh..opq) removing what lower
layers put there, so the result is the image's filesystem as a container
sees it. Read from it: var/lib/dpkg/status and var/lib/dpkg/status.d/*
(every paragraph, whatever its Status, so nothing that may have left
files is skipped), and under usr/share/doc the copyright files and the
links between doc directories.

list prints one tab-separated line per binary package and architecture:
arch, package, version, source package, source version, licence source.
The source is the Source field (`name` or `name (version)`, a binNMU),
else the package itself; Built-Using sources are listed as their own
lines (package `built-using:<package>`, licence: the source's
debian/copyright). The licence source is the
package's own /usr/share/doc/<package>/copyright when the image has it,
else that of another package from the same source that has one (named),
else "absent" (reported, not fatal: the sources below hold
debian/copyright).

collect does the same for the union of every ARCHIVE (both
architectures), then, for each (source, version), fetches the source
package from snapshot.debian.org: the file list with each file's sha1
(/mr/package/<src>/<version>/srcfiles?fileinfo=1), each file by its sha1
(/file/<sha1>), the sha1 checked; the .dsc parsed and every file it names
checked against its Checksums-Sha256 (every file it names must be in
the snapshot's list; a file the snapshot lists that the .dsc does not
name is skipped, with a note).
It fails closed: any source not found, any file that does not check, any
unreadable archive stops it and writes no asset. It writes
DIR/lanternfish-image-sources-<V>.tar (plain tar: the sources are
compressed already), deterministic (sorted, mtime --epoch, default 0,
owner 0), one top directory lanternfish-image-sources-<V>/ holding:
  README             what this is and how it was made
  PACKAGES.tsv       the list above, for every ARCHIVE
  SOURCES.tsv        source, version, file, size, sha256, sha1, the
                     snapshot.debian.org URL it was fetched from
  <source>_<version>/<the .dsc and the files it names>
and prints its size and sha256. --cache keeps fetched files (by sha1)
and file lists between runs; --offline reads only the cache (tests).
The .dsc's OpenPGP signature is not checked (no keyring here): a file is
pinned by the sha1 snapshot.debian.org serves it under, and by the
sha256 in its .dsc.

Image archives and network answers are untrusted input: names are
matched against fixed patterns before any path is built from them, JSON
and paragraphs are bounded, and nothing is extracted to disk.
"""

import hashlib
import io
import json
import os
import posixpath
import re
import sys
import tarfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

SNAPSHOT = "https://snapshot.debian.org"
UA = "lanternfish-release-image-sources"
MAX_JSON = 16 << 20
MAX_STATUS = 64 << 20
MAX_FILE = 2 << 30
PKG = re.compile(r"^[a-z0-9][a-z0-9+.-]+$")
VER = re.compile(r"^(?:[0-9]+:)?[0-9A-Za-z.+~-]+$")
ARCH = re.compile(r"^[a-z0-9-]+$")
FILE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9.+~_-]*$")
DOC = "usr/share/doc/"
STATUS = "var/lib/dpkg/status"
STATUS_D = "var/lib/dpkg/status.d/"


class Refused(Exception):
    pass


def clean(name):
    if ".." in name.split("/"):
        raise Refused(f"member {name!r} has a '..' in its path")
    return posixpath.normpath("/" + name).lstrip("/")


def wanted(n):
    return n == STATUS or n.startswith(STATUS_D) or (n.startswith(DOC) and n.count("/") <= 4)


def image_files(archive):
    """{path: ("file", bytes) | ("link", target) | ("dir", None)} for the
    paths `wanted` keeps, as the image's layers leave them."""
    try:
        outer = tarfile.open(archive, "r:*")
    except (OSError, tarfile.TarError, EOFError, zlib.error) as e:
        raise Refused(f"cannot open {archive}: {e}")
    with outer:
        index = {}
        for m in outer.getmembers():
            index.setdefault(clean(m.name), []).append(m)

        def member(name):
            found = index.get(clean(name)) if isinstance(name, str) else None
            if not found or len(found) != 1 or not found[0].isfile():
                raise Refused(f"{archive}: {name!r} is not one regular file in the archive")
            return found[0]

        m = member("manifest.json")
        if m.size > MAX_JSON:
            raise Refused(f"{archive}: manifest.json is over {MAX_JSON} bytes")
        try:
            manifest = json.loads(outer.extractfile(m).read())
        except ValueError as e:
            raise Refused(f"{archive}: manifest.json is not JSON: {e}")
        if not isinstance(manifest, list) or len(manifest) != 1 or not isinstance(manifest[0], dict):
            raise Refused(f"{archive}: does not hold exactly one image")
        cm = member(manifest[0].get("Config"))
        if cm.size > MAX_JSON:
            raise Refused(f"{archive}: the config is over {MAX_JSON} bytes")
        try:
            cfg = json.loads(outer.extractfile(cm).read())
        except ValueError as e:
            raise Refused(f"{archive}: the config is not JSON: {e}")
        arch = cfg.get("architecture") if isinstance(cfg, dict) else None
        if not isinstance(arch, str) or not ARCH.match(arch):
            raise Refused(f"{archive}: the image names no architecture")
        layers = manifest[0].get("Layers")
        if not isinstance(layers, list) or not layers:
            raise Refused(f"{archive}: the image lists no layers")
        fs = {}
        for layer in layers:
            lm = member(layer)
            try:
                with tarfile.open(fileobj=outer.extractfile(lm), mode="r:*") as lt:
                    apply_layer(fs, lt)
            except (tarfile.TarError, EOFError, zlib.error, OSError) as e:
                raise Refused(f"{archive}: layer {layer} is not a tar: {e}")
        return arch, fs


def apply_layer(fs, lt):
    removed, added = [], {}
    for m in lt:
        n = clean(m.name)
        d, _, base = n.rpartition("/")
        if base == ".wh..wh..opq":
            removed.append((d, True))
            continue
        if base.startswith(".wh."):
            removed.append(((d + "/" if d else "") + base[4:], False))
            continue
        if not wanted(n) and not any(w.startswith(n + "/") for w in (STATUS, STATUS_D, DOC)):
            continue
        if m.isdir():
            added[n] = ("dir", None)
        elif m.issym():
            added[n] = ("link", m.linkname)
        elif m.islnk():
            added[n] = ("hardlink", clean(m.linkname))
        elif m.isfile():
            if n != STATUS and not n.startswith(STATUS_D):
                added[n] = ("file", b"")  # a doc file: only its presence matters
            else:
                if m.size > MAX_STATUS:
                    raise Refused(f"{n} is over {MAX_STATUS} bytes")
                added[n] = ("file", lt.extractfile(m).read())
        else:
            added[n] = ("other", None)
    # A whiteout or an opaque directory hides what the lower layers hold.
    for path, opaque in removed:
        for k in list(fs):
            if (not opaque and k == path) or k.startswith(path + "/") or (opaque and path == ""):
                del fs[k]
    for n, v in added.items():
        if v[0] == "hardlink":
            target = added.get(v[1]) or fs.get(v[1])
            v = target if target and target[0] == "file" else ("other", None)
        if v[0] != "dir":
            # A file or link over a directory replaces everything under it.
            for k in [k for k in fs if k.startswith(n + "/")]:
                del fs[k]
        fs[n] = v


def paragraphs(text):
    para, key = {}, None
    for line in text.split("\n"):
        if not line.strip():
            if para:
                yield para
            para, key = {}, None
            continue
        if line[0] in " \t":
            if key is None:
                raise Refused("a dpkg status continuation line with no field")
            para[key] += "\n" + line
            continue
        k, sep, v = line.partition(":")
        if not sep:
            raise Refused(f"a dpkg status line without a field: {line[:80]!r}")
        key = k.strip()
        para[key] = v.strip()
    if para:
        yield para


def source_of(p):
    pkg, ver = p.get("Package", ""), p.get("Version", "")
    src = p.get("Source")
    if not src:
        return pkg, ver
    m = re.match(r"^(\S+)(?:\s+\((\S+)\))?$", src)
    if not m:
        raise Refused(f"{pkg}: Source field {src!r} is not `name` or `name (version)`")
    return m.group(1), m.group(2) or ver


def built_using(p):
    out = []
    for part in (p.get("Built-Using") or "").replace("\n", " ").split(","):
        part = part.strip()
        if not part:
            continue
        m = re.match(r"^(\S+)\s+\(\s*=\s*(\S+)\s*\)$", part)
        if not m:
            raise Refused(f"{p.get('Package')}: Built-Using entry {part!r} is not `name (= version)`")
        out.append((m.group(1), m.group(2)))
    return out


def resolve(fs, path, depth=0):
    """The entry at PATH, following links inside usr/share/doc."""
    v = fs.get(path)
    if v and v[0] == "link" and depth < 8:
        t = v[1]
        t = posixpath.normpath(posixpath.join(posixpath.dirname(path), t) if not t.startswith("/") else t.lstrip("/"))
        return resolve(fs, t, depth + 1)
    return v


def packages(archive):
    """[(arch, pkg, ver, src, srcver, licence)] of one image archive."""
    arch, fs = image_files(archive)
    texts = []
    if STATUS in fs and fs[STATUS][0] == "file":
        texts.append(fs[STATUS][1])
    for k in sorted(fs):
        if k.startswith(STATUS_D) and fs[k][0] == "file":
            texts.append(fs[k][1])
    if not texts:
        raise Refused(f"{archive}: no dpkg status in the image")
    rows = []
    for raw in texts:
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            raise Refused(f"{archive}: the dpkg status is not UTF-8")
        for p in paragraphs(text):
            pkg, ver = p.get("Package"), p.get("Version")
            if not pkg or not ver:
                raise Refused(f"{archive}: a dpkg paragraph without Package or Version")
            src, sver = source_of(p)
            a = p.get("Architecture") or arch
            for what, value, pat in (("package", pkg, PKG), ("version", ver, VER), ("source", src, PKG),
                                     ("source version", sver, VER), ("architecture", a, ARCH)):
                if not pat.match(value):
                    raise Refused(f"{archive}: {pkg}: {what} {value!r} is not a Debian {what}")
            rows.append([arch, pkg, ver, src, sver, None, a])
            for bsrc, bver in built_using(p):
                if not PKG.match(bsrc) or not VER.match(bver):
                    raise Refused(f"{archive}: {pkg}: Built-Using {bsrc} {bver} is malformed")
                rows.append([arch, f"built-using:{pkg}", ver, bsrc, bver, None, a])
    own = {}
    for r in rows:
        name = r[1]
        if name.startswith("built-using:"):
            continue
        c = resolve(fs, f"{DOC}{name}/copyright")
        if c and c[0] == "file":
            own.setdefault((r[3], r[4]), name)
            r[5] = f"/usr/share/doc/{name}/copyright"
    for r in rows:
        if r[5] is None and r[1].startswith("built-using:"):
            r[5] = "debian/copyright in the source (Built-Using)"
        if r[5] is None:
            other = own.get((r[3], r[4]))
            r[5] = f"/usr/share/doc/{other}/copyright (same source)" if other else "absent"
    return sorted(tuple(r[:6]) for r in rows)


def fetch(url, cache, key, offline):
    path = os.path.join(cache, key) if cache else None
    if path and os.path.isfile(path):
        with open(path, "rb") as f:
            return f.read()
    if offline:
        raise Refused(f"offline, and not in the cache: {url}")
    last = None
    for attempt in range(4):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": UA})
            with urllib.request.urlopen(req, timeout=120) as r:
                data = r.read(MAX_FILE + 1)
            if len(data) > MAX_FILE:
                raise Refused(f"{url} is over {MAX_FILE} bytes")
            break
        except urllib.error.HTTPError as e:
            if e.code == 404:
                raise Refused(f"not found: {url}")
            last = e
        except (urllib.error.URLError, OSError) as e:
            last = e
        time.sleep(2 * (attempt + 1))
    else:
        raise Refused(f"cannot fetch {url}: {last}")
    if path:
        tmp = path + ".tmp"
        with open(tmp, "wb") as f:
            f.write(data)
        os.replace(tmp, path)
    return data


def dsc_files(text):
    """{name: (size, sha256)} from a .dsc's Checksums-Sha256."""
    out, on = {}, False
    for line in text.split("\n"):
        if line.startswith("Checksums-Sha256:"):
            on = True
            continue
        if on:
            if not line.startswith(" "):
                break
            parts = line.split()
            if len(parts) != 3 or not re.match(r"^[0-9a-f]{64}$", parts[0]) or not parts[1].isdigit():
                raise Refused(f"a malformed Checksums-Sha256 line: {line[:100]!r}")
            out[parts[2]] = (int(parts[1]), parts[0])
    if not out:
        raise Refused("the .dsc has no Checksums-Sha256")
    return out


def source_files(src, ver, cache, offline):
    """[(name, data, sha1, url)] of one source package, checked."""
    q = urllib.parse.quote
    url = f"{SNAPSHOT}/mr/package/{q(src, safe='')}/{q(ver, safe='')}/srcfiles?fileinfo=1"
    key = "mr_" + hashlib.sha256(url.encode()).hexdigest()
    raw = fetch(url, cache, key, offline)
    if len(raw) > MAX_JSON:
        raise Refused(f"{src} {ver}: the file list is over {MAX_JSON} bytes")
    try:
        doc = json.loads(raw)
    except ValueError as e:
        raise Refused(f"{src} {ver}: the file list is not JSON: {e}")
    if not isinstance(doc, dict) or not isinstance(doc.get("result"), list) or not isinstance(doc.get("fileinfo"), dict):
        raise Refused(f"{src} {ver}: the file list has no result")
    names = {}
    for e in doc["result"]:
        h = e.get("hash") if isinstance(e, dict) else None
        if not isinstance(h, str) or not re.match(r"^[0-9a-f]{40}$", h):
            raise Refused(f"{src} {ver}: a file list entry without a sha1")
        infos = doc["fileinfo"].get(h)
        if not isinstance(infos, list) or not infos:
            raise Refused(f"{src} {ver}: no name for {h}")
        # One content may be known under several names (the same bytes
        # uploaded as different files); each name maps to one sha1.
        for fname in {i.get("name") for i in infos if isinstance(i, dict)}:
            if not isinstance(fname, str) or not FILE.match(fname):
                raise Refused(f"{src} {ver}: a file name {fname!r} that is not plain")
            if fname in names and names[fname] != h:
                raise Refused(f"{src} {ver}: {fname} has two sha1s")
            names[fname] = h
    dscs = [n for n in names if n.endswith(".dsc")]
    if len(dscs) != 1:
        raise Refused(f"{src} {ver}: {len(dscs)} .dsc files, not one")

    def get(fname):
        h = names[fname]
        furl = f"{SNAPSHOT}/file/{h}"
        data = fetch(furl, cache, "file_" + h, offline)
        if hashlib.sha1(data).hexdigest() != h:
            raise Refused(f"{src} {ver}: {fname} does not match its sha1 {h}")
        return (fname, data, h, furl)

    # The .dsc defines the source package: exactly the files it names,
    # each in the snapshot's list and matching the .dsc's sha256. A file
    # the snapshot also lists under this version but the .dsc does not
    # name is not part of it, and is skipped (said so).
    dsc = get(dscs[0])
    try:
        listed = dsc_files(dsc[1].decode("utf-8"))
    except UnicodeDecodeError:
        raise Refused(f"{src} {ver}: the .dsc is not UTF-8")
    lacking = sorted(n for n in listed if n not in names)
    if lacking:
        raise Refused(f"{src} {ver}: the .dsc names {', '.join(lacking)}, which the snapshot does not list")
    for n in sorted(set(names) - set(listed) - {dscs[0]}):
        print(f"image-sources: note: {src} {ver}: the snapshot also lists {n}, which the .dsc does not name; skipped", file=sys.stderr)
    got = [dsc]
    for n in sorted(listed):
        if not FILE.match(n):
            raise Refused(f"{src} {ver}: the .dsc names {n!r}, not a plain file name")
        f = get(n)
        size, sha = listed[n]
        if len(f[1]) != size or hashlib.sha256(f[1]).hexdigest() != sha:
            raise Refused(f"{src} {ver}: {n} does not match its .dsc")
        got.append(f)
    return got


README = """lanternfish image sources, version {version}

The lanternfish container image (lanternfish-daemon-{version}-<arch>.tar.gz)
holds Debian packages. This archive holds the complete Debian source
package of every one of them, as installed in the images listed below,
and of every source named in a Built-Using field.

PACKAGES.tsv  arch, package, version, source, source version, licence
              source (the copyright file in the image)
SOURCES.tsv   source, version, file, size, sha256, sha1, where it was
              fetched from (snapshot.debian.org)
<source>_<version>/  the .dsc and the files it names; unpack with
              `dpkg-source -x <source>_<version>.dsc`

Made by ops/release/image-sources.py from:
{images}
Each file was checked against the sha1 snapshot.debian.org serves it
under and against the sha256 in its .dsc. The .dsc signatures were not
checked.
"""


def collect(version, out, archives, cache, offline, epoch):
    if not re.match(r"^[0-9]+\.[0-9]+\.[0-9]+$", version):
        raise Refused(f"--version {version!r} is not a release version")
    if not os.path.isdir(out):
        raise Refused(f"--out {out} is not a directory")
    if cache:
        os.makedirs(cache, exist_ok=True)
    rows, images = [], []
    for a in archives:
        r = packages(a)
        rows += r
        h = hashlib.sha256()
        with open(a, "rb") as f:
            for b in iter(lambda: f.read(1 << 20), b""):
                h.update(b)
        images.append(f"  {os.path.basename(a)}  sha256 {h.hexdigest()}  ({r[0][0]}, {len(r)} packages)")
    rows = sorted(set(rows))
    srcs = sorted({(r[3], r[4]) for r in rows})
    top = f"lanternfish-image-sources-{version}"
    members, lines = [], []
    for i, (src, ver) in enumerate(srcs, 1):
        print(f"image-sources: [{i}/{len(srcs)}] {src} {ver}", file=sys.stderr)
        d = f"{src}_{ver.split(':', 1)[-1]}"
        for n, data, h, url in source_files(src, ver, cache, offline):
            members.append((f"{top}/{d}/{n}", data))
            lines.append("\t".join([src, ver, n, str(len(data)), hashlib.sha256(data).hexdigest(), h, url]))
    pk = "arch\tpackage\tversion\tsource\tsource_version\tlicence\n" + "".join("\t".join(r) + "\n" for r in rows)
    sr = "source\tversion\tfile\tsize\tsha256\tsha1\turl\n" + "".join(l + "\n" for l in sorted(lines))
    members += [(f"{top}/README", README.format(version=version, images="\n".join(images)).encode()),
                (f"{top}/PACKAGES.tsv", pk.encode()), (f"{top}/SOURCES.tsv", sr.encode())]
    name = os.path.join(out, f"{top}.tar")
    tmp = name + ".tmp"
    dirs = sorted({posixpath.dirname(n) for n, _ in members} | {top})
    with open(tmp, "wb") as raw, tarfile.open(fileobj=raw, mode="w", format=tarfile.GNU_FORMAT) as t:
        for n, data in sorted([(d, None) for d in dirs] + members, key=lambda x: x[0]):
            ti = tarfile.TarInfo(n)
            ti.mtime, ti.uid, ti.gid, ti.uname, ti.gname = epoch, 0, 0, "", ""
            if data is None:
                ti.type, ti.mode = tarfile.DIRTYPE, 0o755
                t.addfile(ti)
            else:
                ti.size, ti.mode = len(data), 0o644
                t.addfile(ti, io.BytesIO(data))
    os.replace(tmp, name)
    h = hashlib.sha256()
    with open(name, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    print(f"image-sources: {name}: {os.path.getsize(name)} bytes, sha256 {h.hexdigest()}, "
          f"{len(rows)} package lines, {len(srcs)} source packages, {len(lines)} files")
    absent = sorted({(r[0], r[1]) for r in rows if r[5] == "absent"})
    for a, p in absent:
        print(f"image-sources: note: {a} {p}: no copyright file in the image", file=sys.stderr)


def main(argv):
    try:
        if len(argv) >= 3 and argv[1] == "list":
            rows = sorted({r for a in argv[2:] for r in packages(a)})
            sys.stdout.write("arch\tpackage\tversion\tsource\tsource_version\tlicence\n")
            for r in rows:
                sys.stdout.write("\t".join(r) + "\n")
            return 0
        if len(argv) >= 2 and argv[1] == "collect":
            args, version, out, cache, offline, epoch, archives = argv[2:], None, None, None, False, 0, []
            while args:
                a = args.pop(0)
                if a in ("--version", "--out", "--cache", "--epoch") and args:
                    v = args.pop(0)
                    if a == "--version":
                        version = v
                    elif a == "--out":
                        out = v
                    elif a == "--cache":
                        cache = v
                    elif not re.match(r"^[0-9]{1,12}$", v):
                        raise Refused("--epoch must be a number of seconds")
                    else:
                        epoch = int(v)
                elif a == "--offline":
                    offline = True
                elif a.startswith("--"):
                    raise Refused(f"unknown option {a}")
                else:
                    archives.append(a)
            if not version or not out or not archives:
                raise Refused("collect needs --version, --out and at least one ARCHIVE")
            collect(version, out, archives, cache, offline, epoch)
            return 0
        print("usage: image-sources.py list ARCHIVE... | collect --version V --out DIR [--cache DIR] [--offline] [--epoch N] ARCHIVE...", file=sys.stderr)
        return 2
    except Refused as e:
        print(f"image-sources: REFUSED: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))

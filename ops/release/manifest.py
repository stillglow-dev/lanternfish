"""The release MANIFEST (design notes, not published), R127.

    python3 -I ops/release/manifest.py assemble OUT SRC...
    python3 -I ops/release/manifest.py verify DIR

Run through scripts/release-manifest.sh.

MANIFEST is line 1 `lanternfish-release <version>`, then one
`<sha256>  <name>` line per file, sorted by name, and nothing else: the
draft installer parses it with `NF == 2` and an operator checks it with
`sed 1d MANIFEST | shasum -a 256 -c`. What the format has no room for
(each archive's size, its target, the glibc floor of each dynamically
linked Linux binary, lfrg's static musl target, the commit) is in BUILDINFO-<target>.json, which the MANIFEST lists and
so covers.

assemble: each SRC is a scripts/release.sh output (BUILDINFO.json and
SHA256SUMS beside the archives) or an assembled directory (a MANIFEST
fragment for one or more targets, verified first). The archives and the
BUILDINFO, renamed BUILDINFO-<target>.json, are copied into OUT, which
must be absent or empty; the MANIFEST is written and OUT verified. Every
SRC must name one version and one commit, and no version may be -dirty.
On a refusal OUT holds no MANIFEST.

verify: DIR holds the MANIFEST, MANIFEST.sig optionally, and exactly the
files the MANIFEST lists, each a regular file with that sha256. Every name
is a release name of that version. Every BUILDINFO names that version, its
own target and (across targets) one commit. Each server or client archive
is listed, with its size and sha256, by exactly one BUILDINFO: a server
archive by its target's, with a glibc floor for each binary; a static musl
client (lanternfish-client-<v>-<arch>-unknown-linux-musl) by the same
arch's linux-gnu build, which records static.lfrg as that target; any
other client by its target's (a linux-gnu client with a glibc floor).

The MANIFEST and the files are untrusted input here: names are matched
against fixed patterns before any path is built from them.
"""

import hashlib
import json
import os
import re
import shutil
import stat
import sys

HEADER = re.compile(r"^lanternfish-release ([0-9]+\.[0-9]+\.[0-9]+)$")
LINE = re.compile(r"^([0-9a-f]{64})  ([A-Za-z0-9][A-Za-z0-9._+-]*)$")
TARGET = r"[a-z0-9_]+-[a-z0-9_]+-[a-z0-9_]+(?:-[a-z0-9_]+)?"
# The binaries each archive kind carries, for the glibc floor.
SERVER_BINS = ("lanternfish-daemon", "lanternfish")
CLIENT_BINS = ("lfrg",)
GLIBC = re.compile(r"^2\.[0-9]{1,3}(\.[0-9]{1,3})?$")


class Refused(Exception):
    pass


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def kind(name, version):
    """(kind, target-or-arch) for a release name of VERSION, else None."""
    v = re.escape(version)
    for k, pat in (
        ("client", rf"^lanternfish-client-{v}-({TARGET})\.tar\.gz$"),
        ("image", rf"^lanternfish-daemon-{v}-(amd64|arm64)\.tar\.gz$"),
        ("server", rf"^lanternfish-{v}-({TARGET})\.tar\.gz$"),
        ("buildinfo", rf"^BUILDINFO-({TARGET})\.json$"),
    ):
        m = re.match(pat, name)
        if m:
            return k, m.group(1)
    return None


ARCH_OF = {"x86_64": "amd64", "aarch64": "arm64"}


def regular(path):
    st = os.lstat(path)
    return stat.S_ISREG(st.st_mode)


def load_json(path):
    try:
        with open(path, "rb") as f:
            d = json.loads(f.read().decode("utf-8"))
    except (OSError, ValueError) as e:
        raise Refused(f"{os.path.basename(path)} is not readable JSON: {e}")
    if not isinstance(d, dict):
        raise Refused(f"{os.path.basename(path)} is not a JSON object")
    return d


def read_manifest(d):
    """[(sha, name)] and the version, with the format checked."""
    p = os.path.join(d, "MANIFEST")
    if not os.path.lexists(p) or not regular(p):
        raise Refused("no MANIFEST (a regular file) in the directory")
    with open(p, "rb") as f:
        raw = f.read()
    try:
        text = raw.decode("ascii")
    except UnicodeDecodeError:
        raise Refused("MANIFEST is not ASCII")
    if not text.endswith("\n"):
        raise Refused("MANIFEST does not end in a newline")
    lines = text[:-1].split("\n")
    m = HEADER.match(lines[0])
    if not m:
        raise Refused(f"MANIFEST line 1 is not `lanternfish-release <version>` (a clean version): {lines[0][:80]!r}")
    version = m.group(1)
    entries, seen = [], set()
    for i, line in enumerate(lines[1:], start=2):
        lm = LINE.match(line)
        if not lm:
            raise Refused(f"MANIFEST line {i} is not `<sha256>  <name>`: {line[:100]!r}")
        if lm.group(2) in seen:
            raise Refused(f"MANIFEST names {lm.group(2)} twice")
        seen.add(lm.group(2))
        entries.append((lm.group(1), lm.group(2)))
    if not entries:
        raise Refused("MANIFEST lists no file")
    return version, entries


def verify(d):
    version, entries = read_manifest(d)
    listed = {n: s for s, n in entries}
    # Exactly the listed files, plus MANIFEST and an optional MANIFEST.sig.
    for n in sorted(os.listdir(d)):
        if n in ("MANIFEST", "MANIFEST.sig"):
            continue
        if n not in listed:
            raise Refused(f"{n} is in the directory but not listed in MANIFEST")
    if os.path.lexists(os.path.join(d, "MANIFEST.sig")) and not regular(os.path.join(d, "MANIFEST.sig")):
        raise Refused("MANIFEST.sig is not a regular file")
    kinds = {}
    for s, n in entries:
        k = kind(n, version)
        if k is None:
            raise Refused(f"{n} is not a release name of version {version}")
        kinds[n] = k
        p = os.path.join(d, n)
        if not os.path.lexists(p):
            raise Refused(f"{n} is listed in MANIFEST but missing")
        if not regular(p):
            raise Refused(f"{n} is a link or not a regular file")
        got = sha256(p)
        if got != s:
            raise Refused(f"{n}: sha256 {got} is not the MANIFEST's {s}")
    infos = {t: n for n, (k, t) in kinds.items() if k == "buildinfo"}
    commits, owner = set(), {}
    for target, n in sorted(infos.items()):
        b = load_json(os.path.join(d, n))
        if b.get("version") != version:
            raise Refused(f"{n} names version {b.get('version')!r}, the MANIFEST {version}")
        if b.get("target") != target:
            raise Refused(f"{n} names target {b.get('target')!r}")
        if b.get("profile") != "dist":
            raise Refused(f"{n}: profile is {b.get('profile')!r}, not dist")
        c = b.get("commit")
        if not isinstance(c, str) or not re.match(r"^[0-9a-f]{40}$", c):
            raise Refused(f"{n}: no 40-hex commit")
        commits.add(c)
        files = b.get("files")
        if not isinstance(files, list):
            raise Refused(f"{n}: no files list")
        for e in files:
            if not isinstance(e, dict) or not isinstance(e.get("name"), str):
                raise Refused(f"{n}: a files entry without a name")
            fn = e["name"]
            if fn not in listed:
                raise Refused(f"{n} lists {fn}, which the MANIFEST does not")
            if fn in owner:
                raise Refused(f"{fn} is listed by {owner[fn][0]} and {n}")
            if e.get("sha256") != listed[fn]:
                raise Refused(f"{n}: the sha256 of {fn} disagrees with the MANIFEST")
            size = os.lstat(os.path.join(d, fn)).st_size
            if e.get("size") != size:
                raise Refused(f"{n}: the size of {fn} is {e.get('size')!r}, the file {size}")
            owner[fn] = (n, target, b)
    if len(commits) > 1:
        raise Refused(f"the BUILDINFO files name {len(commits)} commits: {sorted(commits)}")
    for fn, (k, t) in sorted(kinds.items()):
        if k in ("client", "server"):
            if fn not in owner:
                raise Refused(f"{fn} is listed in no BUILDINFO (its size and sha256)")
            n, bt, b = owner[fn]
            if k == "server" and bt != t:
                raise Refused(f"{fn} is listed by {n}, a {bt} build")
            if k == "client" and t.endswith("-linux-musl"):
                # A static musl client from a Linux build of the same arch.
                if bt != t[: -len("-musl")] + "-gnu":
                    raise Refused(f"{fn} is listed by {n}, a {bt} build")
                st = b.get("static")
                if not isinstance(st, dict) or st.get("lfrg") != t:
                    raise Refused(f"{n}: lfrg is not recorded static for {t} (static.lfrg)")
                continue
            if k == "client" and bt != t:
                raise Refused(f"{fn} is listed by {n}, a {bt} build")
            if "linux" in t:
                floors = b.get("glibc_floor")
                for bn in SERVER_BINS if k == "server" else CLIENT_BINS:
                    if not isinstance(floors, dict) or not GLIBC.match(str(floors.get(bn, ""))):
                        raise Refused(f"{n}: no glibc floor for {bn} (glibc_floor.{bn})")
        if k == "image" and not any(ARCH_OF.get(x.split("-")[0]) == t and "linux" in x for x in infos):
            raise Refused(f"{fn} has no BUILDINFO for a linux {t} target")
    return version, entries


def sums(path):
    out = {}
    with open(path, "rb") as f:
        for i, line in enumerate(f.read().decode("ascii", "replace").splitlines(), start=1):
            m = re.match(r"^([0-9a-f]{64})  ([A-Za-z0-9][A-Za-z0-9._+-]*)$", line)
            if not m:
                raise Refused(f"{path}: line {i} is not `<sha256>  <name>`")
            out[m.group(2)] = m.group(1)
    return out


def gather(src):
    """[(name, path)] to copy, version, commit, targets, from one SRC."""
    if os.path.isfile(os.path.join(src, "MANIFEST")):
        version, entries = verify(src)
        commit, targets = None, []
        files = []
        for _, n in entries:
            k, t = kind(n, version)
            if k == "buildinfo":
                commit = load_json(os.path.join(src, n)).get("commit")
                targets.append(t)
            files.append((n, os.path.join(src, n)))
        return files, version, commit, targets
    bi = os.path.join(src, "BUILDINFO.json")
    if not os.path.isfile(bi):
        raise Refused(f"{src}: neither a release output (BUILDINFO.json) nor an assembled directory (MANIFEST)")
    b = load_json(bi)
    version, target, commit = b.get("version"), b.get("target"), b.get("commit")
    if not isinstance(version, str) or version.endswith("-dirty"):
        raise Refused(f"{src}: version {version!r} is a dirty build; a release is built from a clean, committed tree")
    if not isinstance(target, str) or not re.match(rf"^{TARGET}$", target):
        raise Refused(f"{src}: BUILDINFO.json names no target")
    checks = {}
    for sf in ("SHA256SUMS", "IMAGE-SHA256SUMS"):
        p = os.path.join(src, sf)
        if os.path.isfile(p):
            for n, s in sums(p).items():
                checks[n] = (s, sf)
    for n, (s, sf) in sorted(checks.items()):
        p = os.path.join(src, n)
        if not os.path.isfile(p) or sha256(p) != s:
            raise Refused(f"{src}: {n} does not match its {sf}")
    files = [(f"BUILDINFO-{target}.json", bi)]
    for n in sorted(os.listdir(src)):
        k = kind(n, version)
        if k and k[0] != "buildinfo":
            if n not in checks:
                raise Refused(f"{src}: {n} is in no SHA256SUMS")
            files.append((n, os.path.join(src, n)))
    return files, version, commit, [target]


def assemble(out, srcs):
    if os.path.lexists(out):
        if os.path.islink(out) or not os.path.isdir(out) or os.listdir(out):
            raise Refused(f"--out {out} must be absent or an empty directory")
    versions, commits, targets, files = set(), set(), [], {}
    for src in srcs:
        f, v, c, ts = gather(src)
        versions.add(v)
        commits.add(c)
        for t in ts:
            if t in targets:
                raise Refused(f"target {t} is given twice")
            targets.append(t)
        for n, p in f:
            if n in files:
                raise Refused(f"{n} is given twice")
            files[n] = p
    if len(versions) != 1:
        raise Refused(f"the inputs name {len(versions)} versions: {sorted(versions)}")
    if len(commits) != 1:
        raise Refused(f"the inputs name {len(commits)} commits: {sorted(map(str, commits))}")
    version = versions.pop()
    if version.endswith("-dirty"):
        raise Refused(f"version {version} is a dirty build")
    made = not os.path.lexists(out)
    os.makedirs(out, exist_ok=True)
    written = []
    try:
        for n, p in sorted(files.items()):
            written.append(n)
            shutil.copyfile(p, os.path.join(out, n))
        lines = [f"lanternfish-release {version}"]
        lines += [f"{sha256(os.path.join(out, n))}  {n}" for n in sorted(files)]
        written.append(".MANIFEST.tmp")
        with open(os.path.join(out, ".MANIFEST.tmp"), "w", encoding="ascii") as f:
            f.write("\n".join(lines) + "\n")
        written.append("MANIFEST")
        os.rename(os.path.join(out, ".MANIFEST.tmp"), os.path.join(out, "MANIFEST"))
        verify(out)
    except BaseException:
        # Only what this run wrote goes; OUT was absent or empty.
        for n in written:
            try:
                os.unlink(os.path.join(out, n))
            except FileNotFoundError:
                pass
        if made:
            os.rmdir(out)
        raise
    return version, targets


def main(argv):
    try:
        if len(argv) >= 3 and argv[1] == "verify" and len(argv) == 3:
            version, entries = verify(argv[2])
            print(f"manifest: ok: {argv[2]}/MANIFEST, lanternfish-release {version}, {len(entries)} files")
            return 0
        if len(argv) >= 4 and argv[1] == "assemble":
            version, targets = assemble(argv[2], argv[3:])
            print(f"manifest: wrote {argv[2]}/MANIFEST (unsigned): lanternfish-release {version}, targets {', '.join(sorted(targets))}")
            with open(os.path.join(argv[2], "MANIFEST")) as f:
                sys.stdout.write(f.read())
            print("manifest: ok")
            return 0
        print("usage: manifest.py assemble OUT SRC... | verify DIR", file=sys.stderr)
        return 2
    except Refused as e:
        print(f"manifest: REFUSED: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))

"""The release MANIFEST (design notes, not published), R127.

    python3 -I ops/release/manifest.py assemble [--complete] OUT SRC...
    python3 -I ops/release/manifest.py verify [--complete] DIR
    python3 -I ops/release/manifest.py check-quickstart FILE VERSION EPOCH

Run through scripts/release-manifest.sh.

MANIFEST is line 1 `lanternfish-release <version>`, then one
`<sha256>  <name>` line per file, sorted by name, and nothing else: the
installer (ops/install/install.sh.in) parses it with `NF == 2` and an operator checks it with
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

An image archive (lanternfish-daemon-<v>-<arch>.tar.gz, one per arch by
its name) needs a linux BUILDINFO of its arch and is read
(ops/release/archive-facts.py): one image, named exactly
lanternfish/daemon:<v> wherever a loader reads a name, whose platform
and daemon binary are linux/<arch>. When any image is listed, every
linux BUILDINFO's arch has its image: a release that ships images ships
them for every Linux architecture it builds.

The quick-start archive (lanternfish-quickstart-<v>.tar.gz) is
platform-neutral: every linux build records it (BUILDINFO "quickstart":
name, size, sha256) and every record must agree with the MANIFEST; it is
read (check-quickstart): one top directory lanternfish-quickstart-<v>/,
exactly quickstart.sh (0755, stamped once with <v>), the four compose
files, operator-guide.md, LICENSE and NOTICE (0644), regular files, owner
and group 0, every mtime the build's source_date_epoch. assemble takes
it once when several inputs hold the same bytes, and refuses inputs whose
copies differ (the archive is not the same from every build).

--complete (the release as published) also requires every asset of the
install contract: for x86_64- and aarch64-unknown-linux-gnu, the server
archive and the static musl client; the aarch64-apple-darwin client; the
quick-start archive; their BUILDINFOs. It refuses any image archive: a
public release carries none (`install.sh --try` builds the image on the
user's own engine from the server archive, R169), so no Debian or git
binary is distributed with it. Image archives are for offline
hand-overs, verified without --complete. A fragment (one build's
assembled directory) is verified without it.

The MANIFEST and the files are untrusted input here: names are matched
against fixed patterns before any path is built from them.
"""

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import zlib

HEADER = re.compile(r"^lanternfish-release ([0-9]+\.[0-9]+\.[0-9]+)$")
LINE = re.compile(r"^([0-9a-f]{64})  ([A-Za-z0-9][A-Za-z0-9._+-]*)$")
TARGET = r"[a-z0-9_]+-[a-z0-9_]+-[a-z0-9_]+(?:-[a-z0-9_]+)?"
# The binaries each archive kind carries, for the glibc floor.
SERVER_BINS = ("lanternfish-daemon", "lanternfish")
CLIENT_BINS = ("lfrg",)
GLIBC = re.compile(r"^2\.[0-9]{1,3}(\.[0-9]{1,3})?$")
# The quick-start archive's files and their modes.
QUICKSTART_FILES = {
    "quickstart.sh": 0o755,
    "compose.yaml": 0o644,
    "compose.repos.yaml": 0o644,
    "compose.team.yaml": 0o644,
    "compose.deploy.yaml": 0o644,
    "compose.v6.yaml": 0o644,
    "operator-guide.md": 0o644,
    "LICENSE": 0o644,
    "NOTICE": 0o644,
}
MAX_QS = 16 << 20
# --complete: the release as published (design notes, not published).
COMPLETE_LINUX = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu")
COMPLETE_CLIENT_ONLY = ("aarch64-apple-darwin",)
AF = os.path.join(os.path.dirname(os.path.abspath(__file__)), "archive-facts.py")
ELF_MACHINE = {0x3E: "amd64", 0xB7: "arm64"}


class Refused(Exception):
    pass


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


# A partial release lists this file in its MANIFEST, so the signed bytes
# themselves say it is not a release; only verify --partial accepts it.
PARTIAL_MARK = "PARTIAL-NOT-A-RELEASE.txt"
PARTIAL_TEXT = ("PARTIAL: the Linux builds without the macOS client. This is not a release: "
                "it is never signed, published or finished.\n")
PARTIAL_REFUSAL = ("this is a PARTIAL release (no macOS client), not a release: it lists " + PARTIAL_MARK +
                   "; only verify --partial takes it, and it cannot be signed, finished or assembled further")


def kind(name, version):
    """(kind, target-or-arch) for a release name of VERSION, else None."""
    if name == PARTIAL_MARK:
        return "partial-mark", None
    v = re.escape(version)
    for k, pat in (
        ("client", rf"^lanternfish-client-{v}-({TARGET})\.tar\.gz$"),
        ("image", rf"^lanternfish-daemon-{v}-(amd64|arm64)\.tar\.gz$"),
        ("quickstart", rf"^lanternfish-quickstart-{v}\.tar\.gz$"),
        ("server", rf"^lanternfish-{v}-({TARGET})\.tar\.gz$"),
        ("buildinfo", rf"^BUILDINFO-({TARGET})\.json$"),
    ):
        m = re.match(pat, name)
        if m:
            return k, (m.group(1) if m.groups() else None)
    return None


def check_quickstart(path, version, epoch):
    """The quick-start archive's layout, modes, owners, mtimes and stamp."""
    name = os.path.basename(path)
    top = f"lanternfish-quickstart-{version}"
    want = {top} | {f"{top}/{f}" for f in QUICKSTART_FILES}
    if not os.path.lexists(path) or not regular(path):
        raise Refused(f"{name} is missing or not a regular file")
    if os.lstat(path).st_size > MAX_QS:
        raise Refused(f"{name} is over {MAX_QS} bytes")
    seen = set()
    try:
        with tarfile.open(path, "r:gz") as t:
            for m in t:
                n = m.name
                if len(seen) >= len(want) or n not in want:
                    raise Refused(f"{name} holds {n!r}, which the quick-start archive does not")
                if n in seen:
                    raise Refused(f"{name} holds {n} twice")
                seen.add(n)
                if n == top:
                    if not m.isdir() or m.mode != 0o755:
                        raise Refused(f"{name}: {n}/ is not a 0755 directory")
                else:
                    mode = QUICKSTART_FILES[n[len(top) + 1:]]
                    if not m.isfile():
                        raise Refused(f"{name}: {n} is not a regular file")
                    if m.mode != mode:
                        raise Refused(f"{name}: {n} has mode {oct(m.mode)}, not {oct(mode)}")
                    if m.size > MAX_QS:
                        raise Refused(f"{name}: {n} is over {MAX_QS} bytes")
                if m.uid != 0 or m.gid != 0:
                    raise Refused(f"{name}: {n} is not owned by 0:0")
                if epoch is not None and m.mtime != epoch:
                    raise Refused(f"{name}: {n} has mtime {m.mtime}, not the build's {epoch}")
                if n == f"{top}/quickstart.sh":
                    text = t.extractfile(m).read()
                    stamp = f'LF_VERSION_DEFAULT="{version}"'.encode()
                    if text.split(b"\n").count(stamp) != 1 or b"@LF_VERSION@" in text:
                        raise Refused(f"{name}: quickstart.sh is not stamped with {version}")
    except (OSError, tarfile.TarError, EOFError, zlib.error) as e:
        raise Refused(f"{name} is not a readable .tar.gz: {e}")
    if seen != want:
        raise Refused(f"{name} lacks {', '.join(sorted(want - seen))}")


def check_image(path, version, arch):
    """archive-facts.py on an image archive: lanternfish/daemon:VERSION,
    linux/ARCH, a daemon binary for ARCH."""
    name = os.path.basename(path)
    want = f"lanternfish/daemon:{version}"
    with tempfile.TemporaryDirectory() as td:
        head = os.path.join(td, "head")
        r = subprocess.run([sys.executable, "-I", AF, path, want, head],
                           stdin=subprocess.DEVNULL, capture_output=True, text=True)
        if r.returncode != 0:
            why = " ".join(r.stderr.split())[:400] or "archive-facts failed"
            raise Refused(f"{name}: {why}")
        facts = r.stdout.splitlines()
        if f"name {want}" not in facts:
            raise Refused(f"{name} does not load as {want}")
        if f"platform linux/{arch}" not in facts:
            got = [f[9:] for f in facts if f.startswith("platform ")]
            raise Refused(f"{name}: the image is {', '.join(got) or 'of no platform'}, not linux/{arch}")
        with open(head, "rb") as f:
            h = f.read(20)
    machine = None
    if len(h) == 20 and h[:4] == b"\x7fELF" and h[4] == 2 and h[5] == 1:
        machine = ELF_MACHINE.get(h[18] | h[19] << 8)
    if machine != arch:
        raise Refused(f"{name}: its lanternfish-daemon is {machine or 'not a 64-bit amd64 or arm64 ELF'}, not {arch}")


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


def verify(d, complete=False, partial=False):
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
    if PARTIAL_MARK in listed and not partial:
        raise Refused(PARTIAL_REFUSAL)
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
    commits, owner, qs_records = set(), {}, []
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
        q = b.get("quickstart")
        if q is not None:
            if "linux" not in target:
                raise Refused(f"{n}: a {target} build records a quick-start archive")
            if not isinstance(q, dict) or not isinstance(q.get("name"), str):
                raise Refused(f"{n}: its quickstart record has no name")
            if q["name"] not in listed:
                raise Refused(f"{n} records {q['name']}, which the MANIFEST does not list")
            if kinds[q["name"]][0] != "quickstart":
                raise Refused(f"{n}: its quickstart record names {q['name']}, not a quick-start archive")
            if q.get("sha256") != listed[q["name"]]:
                raise Refused(f"{n}: the sha256 of {q['name']} disagrees with the MANIFEST")
            size = os.lstat(os.path.join(d, q["name"])).st_size
            if q.get("size") != size:
                raise Refused(f"{n}: the size of {q['name']} is {q.get('size')!r}, the file {size}")
            qs_records.append((n, b.get("source_date_epoch")))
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
        if k == "image":
            if not any(ARCH_OF.get(x.split("-")[0]) == t and "linux" in x for x in infos):
                raise Refused(f"{fn} has no BUILDINFO for a linux {t} target")
            check_image(os.path.join(d, fn), version, t)
        if k == "quickstart":
            if not qs_records:
                raise Refused(f"{fn} is recorded by no linux BUILDINFO (its size and sha256)")
            epochs = {e for _, e in qs_records}
            if len(epochs) != 1 or not isinstance(next(iter(epochs)), int):
                raise Refused(f"the BUILDINFO files recording {fn} name {len(epochs)} source_date_epoch values")
            check_quickstart(os.path.join(d, fn), version, next(iter(epochs)))
    # Images for every Linux architecture built, or none.
    images = {t for k, t in kinds.values() if k == "image"}
    if images:
        for target in sorted(infos):
            a = ARCH_OF.get(target.split("-")[0])
            if "linux" in target and a not in images:
                raise Refused(f"no image archive for {a} (lanternfish-daemon-{version}-{a}.tar.gz), which {infos[target]} builds")
    if partial:
        # The Linux builds without the macOS client, for the Linux install
        # tests when the macOS build is not there. Never a release:
        # --complete refuses it (it lacks the macOS client) and so does
        # release-finish.sh.
        for fn, (k, _) in sorted(kinds.items()):
            if k == "image":
                raise Refused(f"{fn}: a partial release carries no image archive either")
        mac = sorted(n for n in listed if "apple-darwin" in n)
        if mac:
            raise Refused(f"a partial release has no macOS client; {', '.join(mac)} is listed: that is a complete release's file")
        need = {PARTIAL_MARK, f"lanternfish-quickstart-{version}.tar.gz"}
        for target in COMPLETE_LINUX:
            need |= {f"BUILDINFO-{target}.json", f"lanternfish-{version}-{target}.tar.gz",
                     f"lanternfish-client-{version}-{target[: -len('-gnu')]}-musl.tar.gz"}
        missing = sorted(need - set(listed))
        if PARTIAL_MARK in listed:
            with open(os.path.join(d, PARTIAL_MARK), encoding="ascii", errors="replace") as f:
                if f.read() != PARTIAL_TEXT:
                    raise Refused(f"{PARTIAL_MARK} is not the partial release's text")
        if missing:
            raise Refused(f"the partial release is not whole: no {', '.join(missing)}")
    if complete:
        for fn, (k, _) in sorted(kinds.items()):
            if k == "image":
                raise Refused(f"{fn}: a public release carries no image archive (install.sh --try builds the "
                              "image from the server archive); an offline hand-over is verified without --complete")
        need = {f"lanternfish-quickstart-{version}.tar.gz"}
        for target in COMPLETE_LINUX:
            need |= {f"BUILDINFO-{target}.json", f"lanternfish-{version}-{target}.tar.gz",
                     f"lanternfish-client-{version}-{target[: -len('-gnu')]}-musl.tar.gz"}
        for target in COMPLETE_CLIENT_ONLY:
            need |= {f"BUILDINFO-{target}.json", f"lanternfish-client-{version}-{target}.tar.gz"}
        missing = sorted(need - set(listed))
        if missing:
            raise Refused(f"the release is not complete: no {', '.join(missing)}")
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


def assemble(out, srcs, complete=False, partial=False):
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
                # The quick-start archive is platform-neutral: every Linux
                # build writes it, and they must agree byte for byte.
                if (kind(n, v) or ("",))[0] == "quickstart":
                    if sha256(files[n]) == sha256(p):
                        continue
                    raise Refused(f"{n} differs between the inputs: the quick-start archive is not the same from every build")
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
        if partial:
            written.append(PARTIAL_MARK)
            with open(os.path.join(out, PARTIAL_MARK), "w", encoding="ascii") as f:
                f.write(PARTIAL_TEXT)
        names = sorted(list(files) + ([PARTIAL_MARK] if partial else []))
        lines = [f"lanternfish-release {version}"]
        lines += [f"{sha256(os.path.join(out, n))}  {n}" for n in names]
        written.append(".MANIFEST.tmp")
        with open(os.path.join(out, ".MANIFEST.tmp"), "w", encoding="ascii") as f:
            f.write("\n".join(lines) + "\n")
        written.append("MANIFEST")
        os.rename(os.path.join(out, ".MANIFEST.tmp"), os.path.join(out, "MANIFEST"))
        verify(out, complete, partial)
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


PARTIAL_NOTE = "PARTIAL: no macOS client, not a release"


def main(argv):
    try:
        cmd, args = (argv[1] if len(argv) > 1 else ""), argv[2:]
        flags = set()
        while args and args[0] in ("--complete", "--partial"):
            flags.add(args[0])
            args = args[1:]
        if flags == {"--complete", "--partial"}:
            print("usage: --partial and --complete exclude each other", file=sys.stderr)
            return 2
        complete, partial = "--complete" in flags, "--partial" in flags
        tag = ", complete" if complete else f", {PARTIAL_NOTE}" if partial else ""
        if cmd == "verify" and len(args) == 1:
            version, entries = verify(args[0], complete, partial)
            print(f"manifest: ok: {args[0]}/MANIFEST, lanternfish-release {version}, {len(entries)} files{tag}")
            return 0
        if cmd == "assemble" and len(args) >= 2:
            version, targets = assemble(args[0], args[1:], complete, partial)
            print(f"manifest: wrote {args[0]}/MANIFEST (unsigned): lanternfish-release {version}, targets {', '.join(sorted(targets))}")
            with open(os.path.join(args[0], "MANIFEST")) as f:
                sys.stdout.write(f.read())
            print(f"manifest: ok{tag}")
            return 0
        if cmd == "check-quickstart" and len(argv) == 5 and re.match(r"^[0-9]{1,12}$", argv[4]):
            check_quickstart(argv[2], argv[3], int(argv[4]))
            print(f"manifest: ok: {os.path.basename(argv[2])}")
            return 0
        print("usage: manifest.py assemble [--complete|--partial] OUT SRC... | verify [--complete|--partial] DIR | check-quickstart FILE VERSION EPOCH", file=sys.stderr)
        return 2
    except Refused as e:
        print(f"manifest: REFUSED: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))

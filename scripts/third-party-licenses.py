#!/usr/bin/env python3
"""Generate the third-party licence files for the shipped binaries.

    python3 -I scripts/third-party-licenses.py          # rewrite the files
    python3 -I scripts/third-party-licenses.py --check  # exit 1 if stale

Writes, at the repository root:

  THIRD-PARTY-LICENSES.md        every crate the two shipped binaries
                                 (`lanternfish-daemon`, `lanternfish`) depend
                                 on, with version, declared licence, source
                                 and whether it is linked into the binaries
                                 or used only at build time; then the
                                 crates that need review.
  THIRD-PARTY-LICENSE-TEXTS.txt  the licence and notice files each linked
                                 crate ships, verbatim, identical texts
                                 grouped.

The crate set is what `cargo tree` reports for the two binaries on the two
release targets (x86_64 and aarch64 Linux), the same command
`ops/release/build-inner.sh` runs; that script refuses to build if a crate
it links is missing from THIRD-PARTY-LICENSES.md. Licence fields and
sources come from `cargo metadata`. Everything runs `--locked --offline`:
the crate sources must already be in the local cargo registry, those of
every platform, because `cargo metadata` reads the whole dependency graph.
`cargo fetch --locked` puts them there; a `cargo build` fetches only the
crates of its own platform. Nothing is sent anywhere.

Re-run after any change to Cargo.lock and commit the two files.

This lists what the crates declare. It is not legal advice, and a crate's
declared licence does not always cover all of its contents (bundled C
sources, for example); see the review section of the generated file.
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys

ROOTS = ["lanternfish-daemon", "lanternfish-index"]
TARGETS = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
LISTING = "THIRD-PARTY-LICENSES.md"
TEXTS = "THIRD-PARTY-LICENSE-TEXTS.txt"

# Licences accepted without review. An SPDX expression passes if
# it can be satisfied with these alone (any one branch of an OR; every part
# of an AND).
ALLOWED = {
    "Apache-2.0",
    "MIT",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "Unicode-3.0",
    "Unicode-DFS-2016",
    "Zlib",
}

# Licences outside ALLOWED that were reviewed and accepted, with the reason
# printed in the review section. The text must ship in the package.
ACCEPTED = {
    "CDLA-Permissive-2.0": "permissive, text included: accepted",
}

# Licence texts that a published crate does not ship, fetched by hand from the
# crate's own public repository at the matching tag, kept verbatim in
# scripts/third-party-extra/<name>-<version>/ and reproduced in the texts file.
EXTRA = os.path.join(os.path.dirname(os.path.abspath(__file__)), "third-party-extra")

LICENCE_FILE = re.compile(
    r"^(LICEN[CS]E|COPYING|COPYRIGHT|NOTICE|UNLICENSE|AUTHORS)([-._].*)?$", re.I
)
NOTICE_FILE = re.compile(r"^NOTICE([-._].*)?$", re.I)
C_SOURCE = re.compile(r"\.(c|cc|cpp|cxx|h|hpp|s|S|asm)$")


def run(cmd, cwd):
    p = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    if p.returncode != 0:
        sys.exit(f"third-party-licenses: {' '.join(cmd)} failed:\n{p.stderr}")
    return p.stdout


def tree(root, target, edges):
    """`name vX.Y.Z` lines of the non-workspace crates cargo tree reports."""
    cmd = ["cargo", "tree", "--locked", "--offline", "--edges", edges,
           "--target", target, "--prefix", "none", "--format", "{p}"]
    for r in ROOTS:
        cmd += ["-p", r]
    out = set()
    for line in run(cmd, root).splitlines():
        line = line.strip()
        line = re.sub(r" \(\*\)$", "", line)
        line = line.replace(" (proc-macro)", "")
        if not line or " (/" in line or line.startswith("lanternfish"):
            continue  # workspace crates carry their path
        name, _, ver = line.partition(" v")
        out.add((name, ver))
    return out


def tokens(expr):
    expr = expr.replace("/", " OR ")  # legacy `MIT/Apache-2.0`
    return re.findall(r"\(|\)|[^\s()]+", expr)


def satisfiable(expr):
    """True if the SPDX expression can be met with ALLOWED alone."""
    toks = tokens(expr)
    pos = 0

    def atom():
        nonlocal pos
        t = toks[pos]
        pos += 1
        if t == "(":
            v = disj()
            pos += 1  # ")"
            return v
        if pos < len(toks) and toks[pos] == "WITH":
            exc = toks[pos + 1]
            pos += 2
            return f"{t} WITH {exc}" in ALLOWED
        return t in ALLOWED

    def conj():
        nonlocal pos
        v = atom()
        while pos < len(toks) and toks[pos] == "AND":
            pos += 1
            v = atom() and v
        return v

    def disj():
        nonlocal pos
        v = conj()
        while pos < len(toks) and toks[pos] == "OR":
            pos += 1
            v = conj() or v
        return v

    try:
        return disj() and pos == len(toks)
    except IndexError:
        return False


def source_of(pkg):
    src = pkg.get("source") or ""
    if src.startswith("registry+https://github.com/rust-lang/crates.io-index") or src.startswith("sparse+https://index.crates.io"):
        where = "crates.io"
    elif src.startswith("git+"):
        where = src[4:].split("#")[0]
    else:
        where = src or "local"
    repo = pkg.get("repository")
    return f"{where}, {repo}" if repo else where


def licence_files(pkg):
    d = os.path.dirname(pkg["manifest_path"])
    names = set()
    for n in os.listdir(d):
        if LICENCE_FILE.match(n) and os.path.isfile(os.path.join(d, n)):
            names.add(n)
    lf = pkg.get("license_file")
    if lf:
        names.add(os.path.normpath(lf))
    return d, sorted(names)


def extra_files(name, ver):
    d = os.path.join(EXTRA, f"{name}-{ver}")
    if not os.path.isdir(d):
        return d, []
    return d, sorted(n for n in os.listdir(d) if os.path.isfile(os.path.join(d, n)))


def has_c_sources(pkg):
    d = os.path.dirname(pkg["manifest_path"])
    for dirpath, dirnames, files in os.walk(d):
        dirnames[:] = [x for x in dirnames if x not in ("target", ".git")]
        if any(C_SOURCE.search(f) for f in files):
            return True
    return False


def generate(root):
    linked, everything = set(), set()
    for t in TARGETS:
        linked |= tree(root, t, "normal,no-proc-macro")
        everything |= tree(root, t, "normal,build")
    everything |= linked
    meta = json.loads(run(["cargo", "metadata", "--format-version", "1",
                           "--locked", "--offline"], root))
    pkgs = {(p["name"], p["version"]): p for p in meta["packages"]}
    missing = sorted(everything - pkgs.keys())
    if missing:
        sys.exit(f"third-party-licenses: not in cargo metadata: {missing}")

    rows, review, groups = [], [], {}
    for key in sorted(everything):
        p = pkgs[key]
        name, ver = key
        lic = p.get("license")
        use = "linked" if key in linked else "build time only"
        rows.append(f"| {name} | {ver} | {lic or '(none declared)'} | {use} | {source_of(p)} |")
        if not lic:
            review.append(f"- **{name} {ver}**: no SPDX `license` field"
                          + (f"; licence file `{p['license_file']}`" if p.get("license_file") else "")
                          + ". Read the file and decide.")
        elif lic in ACCEPTED:
            review.append(f"- **{name} {ver}** ({use}): `{lic}`, {ACCEPTED[lic]}.")
        elif not satisfiable(lic):
            review.append(f"- **{name} {ver}** ({use}): `{lic}` is not satisfiable with "
                          "Apache-2.0, MIT, BSD-2/3-Clause, ISC, Unicode or Zlib alone.")
        if key not in linked:
            continue
        d, files = licence_files(p)
        if not files:
            d, files = extra_files(name, ver)
            if files:
                review.append(f"- **{name} {ver}** (linked): the published crate ships no "
                              "licence file; the text is taken from the crate's upstream "
                              "repository at the matching tag and included in the texts file.")
        if not files:
            review.append(f"- **{name} {ver}** (linked): the published crate ships no licence "
                          "file, so its copyright and permission notice cannot be reproduced "
                          "from the package. Get the text from the upstream repository.")
        for f in files:
            if NOTICE_FILE.match(os.path.basename(f)):
                review.append(f"- **{name} {ver}** (linked) ships `{f}`; Apache-2.0 §4(d) "
                              "asks that its attribution notices travel with redistributions. "
                              "It is included in the texts file.")
            with open(os.path.join(d, f), "rb") as fh:
                body = fh.read().decode("utf-8", errors="replace").replace("\r\n", "\n").strip() + "\n"
            h = hashlib.sha256(body.encode()).hexdigest()
            groups.setdefault(h, [body, []])[1].append(f"{name} {ver} ({f})")
        if has_c_sources(p):
            review.append(f"- **{name} {ver}** (linked) contains C, C++ or assembly sources. "
                          "The Cargo `license` field may not describe them; check the "
                          "licence of the bundled code.")

    listing = [
        "# Third-party licences",
        "",
        "Generated by `scripts/third-party-licenses.py`; do not edit by hand.",
        "Re-run it after any change to `Cargo.lock`.",
        "",
        "Every crate that the shipped binaries `lanternfish-daemon` and `lanternfish`",
        "depend on, on x86_64 and aarch64 Linux. *linked* crates are compiled into",
        "the binaries; *build time only* crates (build scripts, procedural macros",
        "and their dependencies) run during the build and are not distributed.",
        "The licence is the expression each crate declares in its `Cargo.toml`.",
        f"The full licence texts of the linked crates are in `{TEXTS}`.",
        "",
        f"{len(everything)} crates, {len(linked)} linked.",
        "",
        "| Crate | Version | Licence (declared) | Use | Source |",
        "|---|---|---|---|---|",
        *rows,
        "",
        "## Review notes",
        "",
        "Generated checks, not legal advice. Bundled C, C++ and assembly sources",
        "(ring, blake3, SQLite, tree-sitter) were not individually audited. A crate",
        "is listed if its declared",
        "licence cannot be met with Apache-2.0, MIT, BSD-2-Clause, BSD-3-Clause,",
        "ISC, Unicode or Zlib alone, if it declares none, if a linked crate ships",
        "no licence file, if a linked crate ships a NOTICE file, or if a linked",
        "crate bundles C, C++ or assembly sources.",
        "",
        *(review or ["None."]),
        "",
    ]
    texts = [
        "Licence and notice files of the third-party crates linked into",
        "lanternfish-daemon and lanternfish, reproduced verbatim from each",
        "crate's published package. Identical texts are given once, after the",
        "list of crates that ship them.",
        f"Generated by scripts/third-party-licenses.py; see {LISTING}.",
        "",
    ]
    for h, (body, who) in sorted(groups.items(), key=lambda kv: sorted(kv[1][1])[0]):
        texts.append("=" * 78)
        texts.extend(sorted(who))
        texts.append("-" * 78)
        texts.append(body)
    return "\n".join(listing), "\n".join(texts)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--check", action="store_true",
                    help="exit 1 if the committed files differ from a fresh run")
    ap.add_argument("--root", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."),
                    help="workspace root (default: this script's repository)")
    a = ap.parse_args()
    root = os.path.realpath(a.root)
    listing, texts = generate(root)
    stale = []
    for name, body in ((LISTING, listing), (TEXTS, texts)):
        path = os.path.join(root, name)
        if a.check:
            try:
                with open(path, encoding="utf-8") as fh:
                    if fh.read() != body:
                        stale.append(name)
            except FileNotFoundError:
                stale.append(name)
        else:
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(body)
    if stale:
        sys.exit(f"third-party-licenses: stale, re-run the script: {', '.join(stale)}")


if __name__ == "__main__":
    main()

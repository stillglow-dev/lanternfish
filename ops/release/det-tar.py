"""Write a deterministic .tar.gz (R127, the darwin client archive; macOS
tar has no --sort or --mtime):

    python3 -I ops/release/det-tar.py OUT.tar.gz PARENT NAME SOURCE_DATE_EPOCH

Archives PARENT/NAME as NAME/...: names sorted, every mtime
SOURCE_DATE_EPOCH, owner and group 0 with no names, modes kept (0755 or
0644, nothing else), GNU format, gzip with no name and mtime 0, the same
shape as build-inner.sh's `tar --sort=name ... | gzip -n -9`. Only regular
files and directories are taken; anything else is refused.
"""

import gzip
import os
import stat
import sys
import tarfile


def main(out, parent, name, epoch):
    epoch = int(epoch)
    root = os.path.join(parent, name)
    paths = []
    for d, dirs, files in os.walk(root):
        dirs.sort()
        for n in dirs + sorted(files):
            paths.append(os.path.join(d, n))
    paths = [root] + sorted(paths, key=lambda p: os.path.relpath(p, parent))
    with open(out, "wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tar:
                for p in paths:
                    st = os.lstat(p)
                    rel = os.path.relpath(p, parent)
                    ti = tarfile.TarInfo(rel)
                    ti.mtime, ti.uid, ti.gid, ti.uname, ti.gname = epoch, 0, 0, "", ""
                    mode = stat.S_IMODE(st.st_mode)
                    if mode not in (0o755, 0o644):
                        raise SystemExit(f"det-tar.py: {rel} has mode {oct(mode)}, not 0755 or 0644")
                    ti.mode = mode
                    if stat.S_ISDIR(st.st_mode):
                        ti.type = tarfile.DIRTYPE
                        tar.addfile(ti)
                    elif stat.S_ISREG(st.st_mode):
                        ti.size = st.st_size
                        with open(p, "rb") as f:
                            tar.addfile(ti, f)
                    else:
                        raise SystemExit(f"det-tar.py: {rel} is not a regular file or directory")


if __name__ == "__main__":
    if len(sys.argv) != 5:
        raise SystemExit("usage: det-tar.py OUT.tar.gz PARENT NAME SOURCE_DATE_EPOCH")
    main(*sys.argv[1:])

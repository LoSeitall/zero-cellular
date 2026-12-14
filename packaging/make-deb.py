#!/usr/bin/env python3
"""Portable .deb assembler for hosts without dpkg-deb (e.g. macOS).

Usage: make-deb.py <staged-root> <output.deb>

Produces a standard Debian binary package:
  ar members: debian-binary, control.tar.gz, data.tar.gz
All files are owned by root:root in the archives, matching dpkg-deb
--root-owner-group.  This is a build helper only; it does not install
anything.
"""
import gzip
import io
import os
import stat
import sys
import tarfile
import time

GLOBAL_HEADER = b"!<arch>\n"


def add_member(archive: bytearray, name: str, data: bytes) -> None:
    if len(name) > 16:
        raise SystemExit("ar member name too long: " + name)
    header = (
        name.ljust(16).encode("ascii")
        + str(int(time.time())).encode("ascii").ljust(12)
        + b"0".ljust(6)
        + b"0".ljust(6)
        + b"100644".ljust(8)
        + str(len(data)).encode("ascii").ljust(10)
        + b"`\n"
    )
    assert len(header) == 60
    archive += header
    archive += data
    if len(data) % 2:
        archive += b"\n"


def tar_bytes(root: str, prefix: str) -> bytes:
    raw = io.BytesIO()
    with gzip.GzipFile(fileobj=raw, mode="wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tar:
            root_entry = tarfile.TarInfo("./")
            root_entry.type = tarfile.DIRTYPE
            root_entry.mode = 0o755
            root_entry.mtime = 0
            root_entry.uid = 0
            root_entry.gid = 0
            root_entry.uname = "root"
            root_entry.gname = "root"
            tar.addfile(root_entry)
            entries = []

            def walk(base: str, rel: str) -> None:
                for entry in sorted(os.listdir(base)):
                    path = os.path.join(base, entry)
                    name = (rel + "/" + entry) if rel else entry
                    st = os.lstat(path)
                    if stat.S_ISDIR(st.st_mode):
                        entries.append((name, path, st))
                        walk(path, name)
                    elif stat.S_ISREG(st.st_mode):
                        entries.append((name, path, st))

            walk(root, "")
            for name, path, st in entries:
                info = tarfile.TarInfo("./" + name)
                info.mtime = int(st.st_mtime)
                info.uid = 0
                info.gid = 0
                info.uname = "root"
                info.gname = "root"
                if stat.S_ISDIR(st.st_mode):
                    info.type = tarfile.DIRTYPE
                    info.mode = st.st_mode & 0o7777
                    info.size = 0
                    tar.addfile(info)
                else:
                    info.mode = st.st_mode & 0o7777
                    with open(path, "rb") as stream:
                        data = stream.read()
                    info.size = len(data)
                    tar.addfile(info, io.BytesIO(data))
    return raw.getvalue()


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    stage, output = sys.argv[1], sys.argv[2]
    debian = os.path.join(stage, "DEBIAN")
    if not os.path.isfile(os.path.join(debian, "control")):
        raise SystemExit("missing " + os.path.join(debian, "control"))

    control_data = tar_bytes(debian, "")
    # data.tar.gz must exclude DEBIAN/ and prefixes everything with "./".
    data_entries = []
    for entry in sorted(os.listdir(stage)):
        if entry == "DEBIAN":
            continue
        data_entries.append(entry)
    # Build a temporary view without DEBIAN so tar_bytes can walk it.
    import tempfile
    with tempfile.TemporaryDirectory() as tmp:
        for entry in data_entries:
            src = os.path.join(stage, entry)
            dst = os.path.join(tmp, entry)
            if os.path.isdir(src):
                import shutil
                shutil.copytree(src, dst, symlinks=True)
            else:
                import shutil
                shutil.copy2(src, dst)
        data_data = tar_bytes(tmp, "")

    archive = bytearray(GLOBAL_HEADER)
    add_member(archive, "debian-binary", b"2.0\n")
    add_member(archive, "control.tar.gz", control_data)
    add_member(archive, "data.tar.gz", data_data)
    with open(output, "wb") as stream:
        stream.write(archive)
    print("Built: " + output)


if __name__ == "__main__":
    main()
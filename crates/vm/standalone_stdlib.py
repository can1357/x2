"""Pack the pinned Python library that the JS builtins import in a standalone executable."""

import hashlib
import os
import sys
import zlib
from pathlib import Path

root, output = map(Path, sys.argv[1:])
skip = {"__pycache__", "site-packages", "lib-dynload", "test", "tests", "idlelib", "tkinter", "turtledemo", "ensurepip"}
archive = bytearray()
for directory, dirs, files in os.walk(root):
    dirs[:] = sorted(d for d in dirs if d not in skip and not d.startswith("config-"))
    for leaf in sorted(files):
        file = Path(directory, leaf)
        if file.is_symlink() or leaf.startswith("_sysconfig") or file.suffix in {".pyc", ".so", ".dylib", ".a"}:
            continue
        path = file.relative_to(root).as_posix().encode()
        data = file.read_bytes()
        archive.extend(len(path).to_bytes(4, "little"))
        archive.extend(len(data).to_bytes(4, "little"))
        archive.extend(path)
        archive.extend(data)
(output / "standalone-stdlib.z").write_bytes(zlib.compress(archive, 1))
print(len(archive), hashlib.sha256(archive).hexdigest())

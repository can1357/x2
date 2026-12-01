"""Leaf declarations of os.path's natives (ADR 0223): normpath, splitroot and os.fspath on str
and bytes in hot loops, and path-like objects outside the declared kinds."""

import os
import posixpath


def paths(n):
    names = ["a/./b//c/../d", "//srv/x/../y", "/usr/lib/", "", "../x/./y"]
    raw = [b"/a/b/../c", b"x//y/."]
    total = 0
    for i in range(n):
        name = names[i % 5]
        total += len(posixpath.normpath(name)) + len(posixpath.splitroot(name)[1])
        total += len(os.fspath(name)) + len(posixpath.normpath(raw[i % 2]))
    return total


class Path:
    def __fspath__(self):
        return "/p/./q"


def outside_the_kinds():
    out = [posixpath.normpath(Path()), posixpath.splitroot(Path()), os.fspath(Path())]
    try:
        os.fspath(3)
    except TypeError as error:
        out.append(str(error))
    return out


print(paths(3000))
print(outside_the_kinds())

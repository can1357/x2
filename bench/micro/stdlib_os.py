"""Paths and the file system: os.path, os.stat/listdir/scandir/environ, pathlib, fnmatch, glob.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import fnmatch
import glob
import os
import pathlib
import stat


def os_path_join(n):
    j = os.path.join
    for i in range(n): j('/usr/lib', 'python', 'x.py')
    return j('/usr/lib', 'python', 'x.py')


def os_path_basename_splitext(n):
    b = os.path.basename; s = os.path.splitext
    for i in range(n): s(b('/usr/lib/python/x.py'))
    return s(b('/usr/lib/python/x.py'))


def os_path_exists(n):
    e = os.path.exists
    for i in range(n // 10): e('/usr/lib')
    return e('/usr/lib')


def os_stat(n):
    s = os.stat
    for i in range(n // 10): s('/usr/lib')
    return stat.S_ISDIR(s('/usr/lib').st_mode)


def os_listdir(n):
    for i in range(n // 100): os.listdir('/usr/lib')
    return type(os.listdir('/usr/lib')).__name__


def os_environ_get(n):
    g = os.environ.get
    for i in range(n): g('HOME')
    return g('HOME') is not None


def os_fspath_normpath(n):
    f = os.path.normpath
    for i in range(n): f('/usr/lib/../lib/python/./x.py')
    return f('/usr/lib/../lib/python/./x.py')


def pathlib_join_name(n):
    p = pathlib.PurePosixPath('/usr/lib')
    for i in range(n // 10): (p / 'python' / 'x.py').name
    return (p / 'python' / 'x.py').name


def fnmatch_match(n):
    f = fnmatch.fnmatch
    for i in range(n): f('module.py', '*.py')
    return f('module.py', '*.py')


def glob_usr_lib(n):
    for i in range(n // 5000): glob.glob('/usr/lib/*.dylib')
    return type(glob.glob('/usr/lib/*.dylib')).__name__


def os_walk_scandir(n):
    for i in range(n // 5000):
        for e in os.scandir('/usr/lib'): e.name
    return n


KERNELS = (
    (os_path_join, 40_000),
    (os_path_basename_splitext, 28_000),
    (os_path_exists, 83_000),
    (os_stat, 82_000),
    (os_listdir, 47_000),
    (os_environ_get, 60_000),
    (os_fspath_normpath, 95_000),
    (pathlib_join_name, 45_000),
    (fnmatch_match, 42_000),
    (glob_usr_lib, 1_500_000),
    (os_walk_scandir, 2_300_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()

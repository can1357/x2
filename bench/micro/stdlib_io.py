"""Text and binary output and input: print, TextIOWrapper, BufferedWriter, StringIO, BytesIO, files.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import io
import os
import tempfile

S60 = "ACGT" * 15
devnull = open(os.devnull, 'w'); devnullb = open(os.devnull, 'wb')
_lines = io.StringIO((S60 + '\n') * 1000)
_tmp = tempfile.NamedTemporaryFile('w', delete=False); _tmp.write((S60 + '\n') * 20000); _tmp.close()


def print_file_devnull(n):
    for i in range(n): print(S60, file=devnull)
    return n


def print_two_args_sep(n):
    for i in range(n): print(i, S60, sep='\t', file=devnull)
    return n


def textio_write(n):
    w = devnull.write
    for i in range(n): w(S60)
    return w(S60)


def buffered_write(n):
    w = devnullb.write; b = S60.encode()
    for i in range(n): w(b)
    return w(b)


def stringio_write(n):
    s = io.StringIO(); w = s.write
    for i in range(n): w(S60)
    return s.tell()


def bytesio_write(n):
    s = io.BytesIO(); w = s.write; b = b'abcdefgh'
    for i in range(n): w(b)
    return s.tell()


def stringio_readline(n):
    r = _lines.readline; sk = _lines.seek
    for i in range(n):
        if not r(): sk(0)
    return r()


def file_iter_lines(n):
    c = 0
    while c < n:
        with open(_tmp.name) as f:
            for line in f:
                c += 1
    return c


def open_read_close(n):
    for i in range(n // 50):
        with open(_tmp.name, 'rb') as f: f.read(64)
    with open(_tmp.name, 'rb') as f: return f.read(8)


KERNELS = (
    (print_file_devnull, 69_000),
    (print_two_args_sep, 35_000),
    (textio_write, 300_000),
    (buffered_write, 300_000),
    (stringio_write, 390_000),
    (bytesio_write, 540_000),
    (stringio_readline, 95_000),
    (file_iter_lines, 170_000),
    (open_read_close, 33_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    os.unlink(_tmp.name); devnull.close(); devnullb.close()
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()

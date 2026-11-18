# tier: 6
# features: memoryview, os, zlib, hashlib, bz2, lzma
# expect: stdout
import bz2
import hashlib
import lzma
import os
import zlib


def attempt(label, call):
    try:
        print(label, "->", call())
    except BufferError as error:
        print(label, "BufferError:", error)


strided = memoryview(b"abcdef")[::2]
reverse = memoryview(b"abc")[::-1]
read, write = os.pipe()
attempt("os.write", lambda: os.write(write, strided))
attempt("os.write reversed", lambda: os.write(write, reverse))
attempt("os.write contiguous", lambda: os.write(write, memoryview(b"abcdef")[1:4]))
print("read back", os.read(read, 10))
os.close(read)
os.close(write)
attempt("zlib.compress", lambda: zlib.compress(strided))
attempt("zlib.crc32", lambda: zlib.crc32(strided))
attempt("md5", lambda: hashlib.md5(strided).hexdigest())
attempt("bz2.compress", lambda: len(bz2.compress(strided)))
attempt("lzma.compress", lambda: len(lzma.compress(strided)))
attempt("bytes(strided)", lambda: bytes(strided))

empty = memoryview(b"")[::2]
print("empty strided", empty.contiguous, empty.c_contiguous, empty.f_contiguous)
print("empty slice", memoryview(b"")[:].contiguous, memoryview(b"x")[::2].contiguous)
try:
    print(b"<" + empty)
except TypeError as error:
    print("TypeError:", error)
print(b"<" + memoryview(b"ab")[:])

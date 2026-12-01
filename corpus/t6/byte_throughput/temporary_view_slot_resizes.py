# tier: 6
# features: bytearray, memoryview, array, io, buffer-protocol, operators
# expect: stdout
# Item deletion, slice assignment, += and *= right after temporary views died resize
# (CPython frees the views at once); a referenced view still refuses them.
import array, io

def touch(s):
    len(memoryview(s)[1:])

def delete(s, make):
    touch(s); del s[0:1]

def delete_step(s, make):
    touch(s); del s[::2]

def assign(s, make):
    touch(s); s[0:1] = make(3)

def iadd(s, make):
    touch(s); s += make(2)

def imul(s, make):
    touch(s); s *= 2

def run(name, make):
    for op in (delete, delete_step, assign, iadd, imul):
        s = make(4)
        op(s, make)
        keep = memoryview(s)
        try:
            op(s, make)
            print(name, op.__name__, "no error")
        except BufferError:
            print(name, op.__name__, len(s), "BufferError")
        keep.release()
        print(name, op.__name__, list(s))

run("bytearray", lambda n: bytearray(range(n)))
run("array", lambda n: array.array("i", range(n)))
b = bytearray(b"abcdef")
touch(b)
del b[:1]
touch(b)
b[1:2] = b"xyz"
touch(b)
b += b"++"
touch(b)
b *= 2
print(b)

class Raw(io.RawIOBase):
    def readinto(self, b):
        view = memoryview(b).cast("B")
        view[:3] = b"raw"
        return 3
    def readable(self):
        return True
print(Raw().read(10))

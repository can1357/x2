# tier: 6
# features: pickle, cpython_suite
# expect: stdout
# _pickle caps reads at the current FRAME's end (PEP 3154, gh-154848): an argument crossing
# the boundary and a FRAME opened inside an unfinished one are rejected, from bytes and from
# files; a frame header that drains its frame, and ordinary framed pickles, still load.
from hashlib import sha256
import io
import pickle

H = b"\x80\x04\x95"
BAD = [
    H + b"\x06\x00\x00\x00\x00\x00\x00\x00Vhelloworld\n.",
    H + b"\x06\x00\x00\x00\x00\x00\x00\x00X\x0a\x00\x00\x00helloworld.",
    H + b"\x03\x00\x00\x00\x00\x00\x00\x00C\x0ahelloworld.",
    H + b"\x09\x00\x00\x00\x00\x00\x00\x00cbuiltins\nprint\n.",
    H + b"\x0c\x00\x00\x00\x00\x00\x00\x00N\x95\x00\x00\x00\x00\x00\x00\x00\x00NN.",
]
GOOD = [
    H + b"\x0a\x00\x00\x00\x00\x00\x00\x00N\x95\x00\x00\x00\x00\x00\x00\x00\x00N.",
    H + b"\x02\x00\x00\x00\x00\x00\x00\x00NN" + b"Vok\n.",
]


def readers(data):
    yield "loads", lambda: pickle.loads(data)
    yield "BytesIO", lambda: pickle.load(io.BytesIO(data))
    yield "Buffered", lambda: pickle.load(io.BufferedReader(io.BytesIO(data)))


for data in BAD:
    for name, load in readers(data):
        try:
            print(name, "loaded", load())
        except pickle.UnpicklingError as e:
            print(name, type(e).__name__, e)
for data in GOOD:
    print([load() for name, load in readers(data)])

big = [bytes(range(256)) * 300, "x" * 70000, list(range(20000))]
for proto in (4, 5):
    blob = pickle.dumps(big, protocol=proto)
    print(proto, all(load() == big for name, load in readers(blob)))
# A run of BINFLOATs crosses both list-batch and frame boundaries, and ends before
# a different opcode. Pin the C pickler's framing and negative-zero representation.
numbers = [-0.0, 1.25, float("inf"), -12.5] * 2000 + [17, -0.0]
for proto, digest in (
    (1, "2817a9eb42f9c51cc4b1e2c5a1f358571fccffa3fdb5c30ea626cbb3004e0d4b"),
    (4, "960d470b1558c3820cf0681ee7561379fbb675216c3571c589e8c6fe200dbcb0"),
):
    blob = pickle.dumps(numbers, proto)
    assert sha256(blob).hexdigest() == digest
    for name, load in readers(blob):
        assert sha256(pickle.dumps(load(), proto)).hexdigest() == digest, name

stream = io.BytesIO(pickle.dumps(1, 4) + pickle.dumps("two", 4))
u = pickle.Unpickler(stream)
print(u.load(), u.load())

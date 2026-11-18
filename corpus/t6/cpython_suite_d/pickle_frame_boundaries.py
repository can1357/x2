# tier: 6
# features: pickle, cpython_suite
# expect: stdout
# _pickle caps reads at the current FRAME's end (PEP 3154, gh-154848): an argument crossing
# the boundary and a FRAME opened inside an unfinished one are rejected, from bytes and from
# files; a frame header that drains its frame, and ordinary framed pickles, still load.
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
stream = io.BytesIO(pickle.dumps(1, 4) + pickle.dumps("two", 4))
u = pickle.Unpickler(stream)
print(u.load(), u.load())

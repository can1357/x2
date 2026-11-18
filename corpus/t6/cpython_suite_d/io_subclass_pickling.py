# tier: 6
# features: io, pickle, cpython_suite
# expect: stdout
# CPython creates the _io classes as heap types: __flags__ has Py_TPFLAGS_HEAPTYPE (which
# copyreg's protocol 0/1 reduction reads); subclasses pickle with protocols 2 and up
# (test_io test_pickling_subclass).
import _io
import io
import pickle

HEAP = 1 << 9
names = ["_IOBase", "_RawIOBase", "_BufferedIOBase", "_TextIOBase", "FileIO", "BytesIO",
         "StringIO", "BufferedReader", "BufferedWriter", "BufferedRandom", "BufferedRWPair",
         "TextIOWrapper", "IncrementalNewlineDecoder"]
print([n for n in names if not getattr(_io, n).__flags__ & HEAP])
print(bool(int.__flags__ & HEAP), bool(type(memoryview(io.BytesIO().getbuffer())).__flags__ & HEAP))


class MyBuffered(io.BufferedReader):
    def __init__(self, raw, tag):
        super().__init__(raw)
        self.tag = tag

    def __getstate__(self):
        return self.tag, self.raw.getvalue()

    def __setstate__(self, state):
        tag, value = state
        self.__init__(io.BytesIO(value), tag)


buf = MyBuffered(io.BytesIO(b"data"), tag="ham")
for proto in range(2, pickle.HIGHEST_PROTOCOL + 1):
    new = pickle.loads(pickle.dumps(buf, proto))
    print(proto, type(new).__name__, new.raw.getvalue(), new.tag, buf.closed)

# tier: 6
# features: io, pickle, cpython_suite
# expect: stdout
# The _io buffered and text classes (and the I/O base classes) inherit object.__new__,
# which allocates an uninitialized instance; so copyreg pickles their subclasses at
# protocols 0 and 1 too (test_io test_pickling_subclass).
import io
import pickle

for cls in (io.BufferedReader, io.BufferedWriter, io.BufferedRandom, io.BufferedRWPair,
            io.TextIOWrapper, io.IncrementalNewlineDecoder, io.FileIO, io.BytesIO,
            io.StringIO):
    print(cls.__name__, "__new__" in cls.__dict__, cls.__new__ is object.__new__)
fresh = object.__new__(io.BufferedReader)
try:
    fresh.read()
except ValueError as error:
    print(type(error).__name__, error)


class MyBufferedIO(io.BufferedReader):
    def __init__(self, raw, tag):
        super().__init__(raw)
        self.tag = tag

    def __getstate__(self):
        return self.tag, self.raw.getvalue()

    def __setstate__(self, state):
        tag, value = state
        self.__init__(io.BytesIO(value), tag)


buffered = MyBufferedIO(io.BytesIO(b"data"), tag="ham")
for protocol in range(pickle.HIGHEST_PROTOCOL + 1):
    copy = pickle.loads(pickle.dumps(buffered, protocol))
    print(protocol, type(copy).__name__, copy.raw.getvalue(), copy.tag, copy.read())
try:
    pickle.dumps(io.BufferedReader(io.BytesIO(b"x")), 2)
except TypeError as error:
    print("TypeError", error)
print(io.TextIOWrapper(io.BytesIO(b"ab\ncd"), encoding="utf-8").readline())

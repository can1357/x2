# tier: 6
# features: io, buffer, cpython_suite
# expect: stdout
# io.RawIOBase.read() resizes its buffer to what readinto() filled and takes its bytes, so
# a readinto() that keeps a memoryview of the buffer makes it raise BufferError (gh-60107);
# a view that died does not (test_io test_RawIOBase_read_gh60107).
import io


class Keeps(io.RawIOBase):
    def readinto(self, buffer):
        self.view = memoryview(buffer)
        buffer[0:4] = b"1234"
        return 3


class Drops(io.RawIOBase):
    def readinto(self, buffer):
        view = memoryview(buffer)
        view[0:4] = b"abcd"
        return 3


for raw in (Keeps(), Drops()):
    try:
        print(type(raw).__name__, raw.read(4))
    except BufferError as error:
        print(type(raw).__name__, "BufferError:", error)

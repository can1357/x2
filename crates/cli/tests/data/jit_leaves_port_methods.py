"""Methods of ported classes (`#[native(py, open)]`, ADR 0218) called from traces: their bodies
read attributes through the protocol and may run Python, so traces call them directly as
calls that may run Python; overrides, a raising call, throwing callbacks, nested frames and
a replaced buffer keep the source's results."""

import http.client
import sys


class Connection(http.client.HTTPConnection):
    def connect(self):
        raise OSError("no network")


def requests(n):
    c = Connection("example.com")
    c._buffer = []
    total = 0
    for i in range(n):
        c._validate_method("GET")
        c._validate_path("/index")
        line = c._encode_request("GET /%d HTTP/1.1" % i)
        c._output(line)
        total += len(c._buffer[-1])
    return total, len(c._buffer)


def refused(n):
    c = Connection("example.com")
    caught = 0
    for i in range(n):
        try:
            c._validate_path("/a b" if i % 2 else "/ab")
        except http.client.InvalidURL:
            caught += 1
    return caught


class Logged(list):
    def append(self, line):
        super().append(line.upper())


class Counting(Connection):
    def _encode_request(self, request):
        self.encoded = getattr(self, "encoded", 0) + 1
        return super()._encode_request(request)


def overridden(n):
    c = Counting("example.com")
    c._buffer = Logged()
    for i in range(n):
        c._output(c._encode_request("get /%d" % (i % 3)))
    return c.encoded, c._buffer[-3:]


class FlakyBuffer(list):
    def __init__(self):
        super().__init__()
        self.calls = 0

    def append(self, line):
        self.calls += 1
        if self.calls % 2 == 0:
            raise ValueError("reject")
        super().append(line)


def throwing_callback(n):
    c = Connection("example.com")
    c._buffer = FlakyBuffer()
    caught = 0
    for i in range(n):
        try:
            c._output(b"x")
        except ValueError:
            caught += 1
    return caught, len(c._buffer)


class FrameInspectingBuffer(list):
    def append(self, line):
        # Walk caller frames across the native `_output` boundary: the nested Python
        # helper `emit_one` and its caller `nested_frames` must both be live frames.
        names = []
        f = sys._getframe(1)
        while f is not None and len(names) < 4:
            names.append(f.f_code.co_name)
            f = f.f_back
        super().append(("emit_one" in names and "nested_frames" in names, line))


def emit_one(c, text):
    line = c._encode_request(text)
    c._output(line)
    return len(c._buffer)


def nested_frames(n):
    c = Connection("example.com")
    c._buffer = FrameInspectingBuffer()
    last = 0
    for i in range(n):
        last = emit_one(c, "GET /%d" % (i % 3))
    return last, c._buffer[-3:]


print(requests(2000))
print(refused(2000))
print(overridden(2000))
print(throwing_callback(2000))
print(nested_frames(2000))

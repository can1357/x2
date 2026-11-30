# tier: 6
# features: io, print
# expect: stdout
import io

# print() to text wrappers: buffered, write-through and line-buffered, over a Python raw
# layer (which must see CPython's separate writes) and over native buffered layers.
class RawRecorder(io.RawIOBase):
    def __init__(self):
        self.calls = []
    def writable(self):
        return True
    def write(self, data):
        self.calls.append(bytes(data))
        return len(data)

for write_through, line_buffering in ((False, False), (True, False), (False, True), (True, True)):
    raw = RawRecorder()
    text = io.TextIOWrapper(raw, encoding="ascii", write_through=write_through,
                            line_buffering=line_buffering)
    print(1, "a\nb", 2.0, sep="\n", end="!", file=text)
    print("x", None, file=text)
    print(len(raw.calls), raw.calls)
    text.flush()
    print(len(raw.calls), raw.calls)

    data = io.BytesIO()
    text = io.TextIOWrapper(io.BufferedWriter(data, 256), encoding="utf-8",
                            write_through=write_through, line_buffering=line_buffering)
    for i in range(300):
        print(i, "item", i * 0.5, sep="\t", file=text)
        if i == 150:
            print(len(data.getvalue()))
    text.flush()
    print(len(data.getvalue()), data.getvalue()[-40:])

# The encoding error is raised at the same piece, after the earlier pieces.
for write_through in (False, True):
    data = io.BytesIO()
    text = io.TextIOWrapper(data, encoding="ascii", write_through=write_through)
    try:
        print(1, "caf\xe9", 2, file=text)
    except UnicodeEncodeError as error:
        print(type(error).__name__, error.start, error.end)
    text.flush()
    print(data.getvalue())

# A closed sink, and a shadowing instance write on a wrapper.
text = io.TextIOWrapper(io.BufferedWriter(io.BytesIO()), encoding="utf-8")
text.close()
try:
    print(1, "a", file=text)
except ValueError as error:
    print("ValueError", error)
text = io.TextIOWrapper(io.BufferedWriter(io.BytesIO()), encoding="utf-8")
seen = []
text.write = seen.append
print(1, "a", None, file=text)
print(seen)

# tier: 6
# features: io, print
# expect: stdout
import io
import os
import tempfile

# print() and write() through a TextIOWrapper whose pending bytes flush into a BufferedWriter
# over a real file: what reaches the file, and when, follows CPython's two layers (the text
# chunk, then the binary window, then the descriptor) in loops the tracing tiers compile.
directory = tempfile.mkdtemp()


def sizes(lines, window, write_through=False):
    path = os.path.join(directory, f"out{window}{write_through}")
    raw = io.FileIO(path, "w")
    text = io.TextIOWrapper(io.BufferedWriter(raw, window), encoding="utf-8",
                            write_through=write_through)
    seen = []
    line = "acgt" * 15
    for i in range(lines):
        print(line, file=text)
        if i % 97 == 0:
            text.write(str(i) + "\n")
        if i % 500 == 0:
            seen.append((i, os.fstat(raw.fileno()).st_size, text.buffer.tell(), raw.tell()))
    text.flush()
    seen.append(("end", os.fstat(raw.fileno()).st_size, text.buffer.tell(), raw.tell()))
    text.close()
    with open(path, "rb") as data:
        content = data.read()
    os.unlink(path)
    return seen, len(content), content[-30:]


for window in (8192, 16384, 131072, 100):
    for write_through in (False, True):
        print(window, write_through, sizes(3000, window, write_through))

# An instance write on the binary layer receives the text layer's flushes.
path = os.path.join(directory, "shadow")
raw = io.FileIO(path, "w")
buffer = io.BufferedWriter(raw, 65536)
calls = []
buffer.write = lambda data: calls.append(len(data)) or len(data)
text = io.TextIOWrapper(buffer, encoding="ascii")
for i in range(1000):
    print("x" * 50, file=text)
text.flush()
print(len(calls), sum(calls), os.fstat(raw.fileno()).st_size)
del buffer.write
text.close()
os.unlink(path)

os.rmdir(directory)

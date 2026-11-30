# tier: 6
# features: io, print
# expect: stdout
import io
import os
import tempfile

# print() into a TextIOWrapper over a BufferedWriter over a real file, with the binary layer
# written and the file seeked between text writes, and the file closed under the layers.
directory = tempfile.mkdtemp()

# The binary layer written directly between text writes between text writes, and a seek of the file under it.
path = os.path.join(directory, "mixed")
raw = io.FileIO(path, "w+")
text = io.TextIOWrapper(io.BufferedWriter(raw, 4096), encoding="ascii")
for i in range(400):
    print("line", i, file=text)
    if i % 50 == 0:
        text.buffer.write(b"<%d>" % i)
    if i == 200:
        text.flush()
        raw.seek(0)
        text.buffer.seek(0, 2)
text.flush()
print(os.fstat(raw.fileno()).st_size, text.buffer.tell())
text.close()
with open(path, "rb") as data:
    content = data.read()
print(len(content), content[:40], content[-40:])
os.unlink(path)

# A closed file under the binary layer: the text layer's flush raises as CPython's does.
path = os.path.join(directory, "closed")
raw = io.FileIO(path, "w")
text = io.TextIOWrapper(io.BufferedWriter(raw, 65536), encoding="ascii")
try:
    for i in range(1000):
        print("y" * 50, file=text)
        if i == 600:
            raw.close()
except ValueError as error:
    print(i, "ValueError", error)
os.unlink(path)
os.rmdir(directory)

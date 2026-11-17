# tier: 5
# features: io, subprocess, finalization
# expect: stdout
# Files a program leaves open are flushed and closed at interpreter exit, writer before file.
import os, subprocess, sys, tempfile

CHILD = r'''
import io, os, sys
d = sys.argv[1]
t = open(os.path.join(d, "text.txt"), "w")
t.write("hello text")
b = open(os.path.join(d, "bin.dat"), "wb")
b.write(b"hello bytes")
a = open(os.path.join(d, "text.txt.append"), "a", encoding="utf-8")
a.write("caf\u00e9")
big = open(os.path.join(d, "big.txt"), "w")
big.write("x" * 100000 + "end")
raw = open(sys.stdout.fileno(), "wb", closefd=False)
raw.write(b"through a pipe")
buf = io.BytesIO(b"view")
view = buf.getbuffer()
pair = [open(os.path.join(d, "pair.txt"), "w")]
pair.append(pair)
pair[0].write("in a cycle")
'''

def env():
    e = dict(os.environ)
    e.pop("PYTHONUNBUFFERED", None)
    return e

with tempfile.TemporaryDirectory() as tmp:
    proc = subprocess.run([sys.executable, "-c", CHILD, tmp], capture_output=True, env=env())
    print(proc.returncode, proc.stdout, proc.stderr)
    for name in sorted(os.listdir(tmp)):
        with open(os.path.join(tmp, name), "rb") as f:
            data = f.read()
        print(name, len(data), data[-12:])

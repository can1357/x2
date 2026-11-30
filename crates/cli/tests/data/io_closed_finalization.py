# RUN: %tiers %s
# STDOUT: ok
# Closed FileIO, buffered and text streams need no finalizer, but a layer reopened by
# __init__ makes the closed streams over it finalize (close) it again, as in CPython.
import gc
import io
import os
import sys
import tempfile
import warnings
import weakref

fd, path = tempfile.mkstemp()
os.write(fd, b"line one\nline two\n")
os.close(fd)
warnings.simplefilter("error", ResourceWarning)

refs = []
for _ in range(200):
    f = open(path)
    assert f.read(4) == "line"
    f.close()
    refs.append(weakref.ref(f))
    refs.append(weakref.ref(f.buffer))
    refs.append(weakref.ref(f.buffer.raw))
del f
gc.collect()
assert all(r() is None for r in refs)

# Reopened layers make the finalizers below warn and fail; only their effect is checked.
warnings.simplefilter("ignore", ResourceWarning)
sys.unraisablehook = lambda unraisable: None

# A FileIO reopened under a closed buffered stream: the stream's finalizer closes it.
raw = io.FileIO(path, "r")
buffered = io.BufferedReader(raw)
buffered.close()
raw.__init__(path, "r")
assert not raw.closed and not buffered.closed
del buffered
gc.collect()
assert raw.closed

# The same two layers down, under a text wrapper.
raw = io.FileIO(path, "r")
text = io.TextIOWrapper(io.BufferedReader(raw), encoding="utf-8")
text.close()
raw.__init__(path, "r")
assert not text.closed
del text
gc.collect()
assert raw.closed

# A buffered stream reopened under a closed wrapper.
buffered = io.BufferedReader(io.FileIO(path, "r"))
text = io.TextIOWrapper(buffered, encoding="utf-8")
text.close()
buffered.__init__(io.FileIO(path, "r"))
del text
gc.collect()
assert buffered.closed

# A reopened FileIO is finalized itself again: closed, with a ResourceWarning.
raw = io.FileIO(path, "r")
raw.close()
raw.__init__(path, "r")
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always", ResourceWarning)
    del raw
    gc.collect()
assert [w.category for w in caught] == [ResourceWarning], caught
os.unlink(path)
print("ok")

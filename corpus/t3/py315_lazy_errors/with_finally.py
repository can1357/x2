# tier: 3
# features: py315, lazy_import, with, finally
# expect: stdout
# A failing lazy import inside with/finally: cleanup order and chaining.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(name, text):
    with open(os.path.join(tmp.name, name), "w") as handle:
        handle.write(text)
write("le_bad.py", "raise LookupError('le_bad failed')\n")
lazy import le_bad
class CM:
    def __enter__(self):
        print("enter")
        return self
    def __exit__(self, typ, exc, tb):
        print("exit sees", typ.__name__ if typ else None, type(exc.__cause__).__name__ if exc else None)
        return False
try:
    with CM():
        print("inside")
        le_bad.attr
except LookupError as exc:
    print("outer caught", exc)
def f():
    try:
        return le_bad
    finally:
        print("finally runs")
try:
    f()
except LookupError as exc:
    print("caught from function", exc, "|", exc.__cause__)
try:
    try:
        le_bad
    except LookupError:
        raise RuntimeError("wrapped")
except RuntimeError as exc:
    print(type(exc.__context__).__name__, exc.__context__, "| context cause:", type(exc.__context__.__cause__).__name__)

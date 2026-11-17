import os
import sys
import tempfile

sys.path.insert(0, sys.argv[1])
import errors_objects as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except BaseException as error:
        print(label, "!!", type(error).__name__, repr(str(error)), error.args)


class MyOSError(OSError):
    pass


for code in (0, 2, 13, 17, 21, 1000):
    show(f"errno {code}", lambda c=code: m.from_errno(0, c, OSError))
for which in range(1, 6):
    show(f"errno variant {which}", lambda w=which: m.from_errno(w, 2, OSError))
show("errno subclass", lambda: m.from_errno(2, 2, MyOSError))
show("errno ValueError", lambda: m.from_errno(0, 2, ValueError))
show("errno RuntimeError", lambda: m.from_errno(1, 13, RuntimeError))

for label, sub, msg, name, path in [
    ("plain", None, "no module", "mod", "/p/mod.py"),
    ("NULL name/path", None, "msg only", ..., ...),
    ("NULL msg", None, ..., "mod", None),
    ("non-str msg", None, 5, None, None),
    ("subclass", ModuleNotFoundError, "mnf", "pkg.x", None),
    ("cycle subclass", ImportCycleError, "cyc", "a", "b"),
    ("not a subclass", ValueError, "v", None, None),
    ("not a class", 5, "v", None, None),
]:
    show(f"import_error {label}", lambda s=sub, a=msg, n=name, p=path: m.import_error(s, a, n, p))

pending_kinds = [
    ("syntax", SyntaxError("bad syntax")),
    ("syntax with location", SyntaxError("x", ("old.py", 9, 9, "text line\n", 9, 10))),
    ("indentation", IndentationError("indent")),
    ("value", ValueError("not syntax")),
]
for label, pending in pending_kinds:
    for which in range(5):
        show(f"syntax_location {which} {label}", lambda w=which, p=pending: m.syntax_location(w, p))

with tempfile.TemporaryDirectory() as tmp:
    path = os.path.join(tmp, "src.py")
    with open(path, "w", encoding="utf-8") as handle:
        handle.write("first line\n    second \u00e9\nthird no newline")
    for line in (0, 1, 2, 3, 4, -1):
        show(f"program_text {line}", lambda l=line: m.program_text(path, l))
    show("program_text missing", lambda: m.program_text(os.path.join(tmp, "nope.py"), 1))
    show("program_text bytes path", lambda: m.program_text(path.encode(), 1))
    with open(path, "wb") as handle:
        handle.write(b"ok\n\xff\xfe bad utf8\n")
    show("program_text bad utf-8", lambda: m.program_text(path, 2))

for label, name, doc, base, dict_ in [
    ("simple", "pkg.mod.Error", ..., ..., ...),
    ("doc", "mod.Documented", "The doc.", ..., ...),
    ("doc NULL", "mod.NoDoc", None, ..., ...),
    ("base class", "mod.Sub", ..., LookupError, ...),
    ("base tuple", "mod.Multi", ..., (KeyError, AttributeError), ...),
    ("dict", "mod.WithDict", ..., ..., {"x": 1, "__module__": "ignored"}),
    ("dict with doc", "mod.DocDict", "doc arg", ..., {"__doc__": "dict doc"}),
    ("no dot", "NoDot", ..., ..., ...),
    ("bad dict", "mod.BadDict", ..., ..., 5),
    ("bad base", "mod.BadBase", ..., 5, ...),
    ("bad base layout", "mod.BadLayout", ..., (KeyError, OSError), ...),
]:
    show(f"new_exception {label}", lambda n=name, d=doc, b=base, dd=dict_: m.new_exception(n, d, b, dd)[:2])

try:
    try:
        raise KeyError("ctx")
    except KeyError:
        raise ValueError("v", 2) from TypeError("cause")
except ValueError as error:
    show("accessors raised", lambda: m.accessors(error))
show("accessors fresh", lambda: m.accessors(OSError(2, "x")))
show("unicode_errors", m.unicode_errors)

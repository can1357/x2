# tier: 5
# features: py315, lazy_import, syntaxerror
# expect: stdout
# Where 'lazy import' is rejected, and with which message.
import warnings
cases = [
    "def f():\n    lazy import x",
    "async def f():\n    lazy import x",
    "class C:\n    lazy import x",
    "try:\n    lazy import x\nexcept ImportError:\n    pass",
    "try:\n    pass\nexcept:\n    lazy import x",
    "try:\n    pass\nfinally:\n    lazy import x",
    "try:\n    pass\nexcept* E:\n    lazy import x",
    "lazy from x import *",
    "lazy from __future__ import annotations",
    "from x lazy import y",
    "lazy import",
    "lazy import x as y.z",
    "lazy def f(): pass",
    "lazy x",
    "lambda: (lazy import x)",
    "lazy from . import x",
    "lazy import a.b.c as d, e",
    "import lazy",
    "lazy from lazy import lazy",
]
for src in cases:
    try:
        compile(src, "<case>", "exec")
        print("ok   ", repr(src))
    except SyntaxError as exc:
        print("error", repr(src), "|", exc.msg, exc.lineno, exc.offset)
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    compile("from . lazy import y", "<warn>", "exec")
for w in caught:
    print(w.category.__name__, w.message)

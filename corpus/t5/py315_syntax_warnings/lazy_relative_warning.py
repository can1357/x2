# tier: 5
# features: py315, lazy_import, syntaxwarning
# expect: stdout
# 'from . lazy import x' is the relative module 'lazy'; CPython 3.15 warns it may be a typo.
import warnings
for src in ["from . lazy import y", "from .. lazy import y", "from ... lazy import y",
            "from .lazy import y", "from ...lazy import y", "lazy from . import y",
            "from . lazy.sub import y", "from .\\\n    lazy import y"]:
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        compile(src, "<case>", "exec")
    print(repr(src), [(w.category.__name__, w.lineno, str(w.message)) for w in caught])
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        try:
            compile(src, "<case>", "exec")
        except SyntaxError as err:
            print("   error", err.msg, err.lineno, err.offset, err.text)

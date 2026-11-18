# tier: 6
# features: importlib, pickle, builtins
# expect: stdout
import builtins
import pickle
import sys


def attempt(label, action):
    try:
        print(label, "->", action())
    except Exception as error:
        context = error.__context__
        shown = type(context).__name__ if context is not None else None
        print(label, type(error).__name__, error, shown, error.__suppress_context__)


attempt("leading dot", lambda: __import__(".os"))
print(" loaded", ".os" in sys.modules)
attempt("leading dot missing", lambda: __import__(".no_such_module_zz"))
attempt("empty", lambda: __import__(""))
attempt("level 1, globals omitted", lambda: __import__("x", level=1))
attempt("level 1, globals None", lambda: __import__("x", None, None, (), 1))
attempt("level 1, empty globals", lambda: __import__("x", {}, None, (), 1))


def not_a_package():
    import json.decoder.missing  # noqa: F401


attempt("not a package", not_a_package)

seen = []
original = builtins.__import__


def spy(name, *args, **kwargs):
    seen.append(name)
    return original(name, *args, **kwargs)


def function():
    pass


builtins.__import__ = spy
try:
    print("pickled", pickle.loads(pickle.dumps(function)) is function)
    print("pickled join", pickle.loads(pickle.dumps(sys.intern)) is sys.intern)
finally:
    builtins.__import__ = original
print("imports seen", sorted(set(seen)))

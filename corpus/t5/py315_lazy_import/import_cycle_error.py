# tier: 5
# features: py315, lazy_import, import, exceptions
# expect: stdout
# A lazy import that needs itself while resolving raises ImportCycleError.
print(ImportCycleError.__mro__)
print(issubclass(ImportCycleError, ImportError), ImportCycleError.__doc__)
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("cy_self.py", "import __main__\nprint('cy_self body')\nME = __main__.cy_self\n")
lazy import cy_self
try:
    cy_self.ME
except ImportCycleError as exc:
    print(type(exc).__name__, exc)
    print("cause:", type(exc.__cause__).__name__, exc.__cause__)
    print("is ImportError:", isinstance(exc, ImportError))
print("cy_self" in sys.modules)
e = ImportCycleError("custom", name="mod", path="p")
print(e, e.name, e.path, e.args, repr(e))
try:
    raise ImportCycleError("plain")
except ImportError as exc:
    print("caught as ImportError:", type(exc).__name__, exc.msg)

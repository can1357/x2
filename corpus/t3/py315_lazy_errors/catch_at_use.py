# tier: 3
# features: py315, lazy_import, exceptions
# expect: stdout
# 'except ImportError' at the use site does not catch errors raised by the module body.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(name, text):
    with open(os.path.join(tmp.name, name), "w") as handle:
        handle.write(text)
write("cs_type.py", "raise TypeError('module body type error')\n")
write("cs_imp.py", "import cs_nonexistent_dependency\n")
lazy import cs_type
lazy import cs_imp
def probe(label, thunk):
    try:
        try:
            thunk()
        except ImportError as exc:
            print(label, "ImportError branch:", type(exc).__name__, exc)
    except TypeError as exc:
        print(label, "escaped to outer TypeError:", exc, "| cause:", exc.__cause__)
probe("cs_type", lambda: cs_type)
probe("cs_imp", lambda: cs_imp)
try:
    cs_imp
except ModuleNotFoundError as exc:
    print("name of missing module:", exc.name, "| cause:", exc.__cause__)

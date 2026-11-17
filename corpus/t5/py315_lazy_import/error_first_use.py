# tier: 5
# features: py315, lazy_import, import, exceptions
# expect: stdout
# A missing module is reported at first use, not at the statement.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
# A try statement cannot guard the lazy import itself: that is a SyntaxError.
try:
    compile("try:\n    lazy import x\nexcept ImportError:\n    pass\n", "<guard>", "exec")
except SyntaxError as exc:
    print("SyntaxError", exc.msg, exc.lineno)
lazy import li_missing_module_xyz
print("statement passed")
try:
    li_missing_module_xyz.anything
except ModuleNotFoundError as exc:
    print(type(exc).__name__, exc, exc.name)
    print("cause:", type(exc.__cause__).__name__, exc.__cause__)
    print("context is cause:", exc.__context__ is exc.__cause__, exc.__suppress_context__)
# The binding stays a proxy, so the next use fails again.
print(type(globals()["li_missing_module_xyz"]).__name__)
try:
    li_missing_module_xyz
except ImportError as exc:
    print("again", type(exc).__name__, exc)
# Creating the module afterwards lets resolution succeed.
write("li_missing_module_xyz.py", "OK = 'now present'\n")
import importlib
importlib.invalidate_caches()
print(li_missing_module_xyz.OK)

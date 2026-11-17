# tier: 5
# features: py315, lazy_import, import
# expect: stdout
# Lazy-importing a module that is already loaded still binds a proxy.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("al_mod.py", "print('load al_mod')\nV = 1\n")
import al_mod
lazy import al_mod as again
print(type(globals()["again"]).__name__, "al_mod" in sys.lazy_modules)
print(again is al_mod, type(globals()["again"]).__name__)
lazy import sys as lazy_sys
print(type(globals()["lazy_sys"]).__name__, lazy_sys is sys)
# Rebinding the module in sys.modules before first use changes the result.
lazy import al_mod as swapped
import types
sys.modules["al_mod"] = types.SimpleNamespace(V="replacement")
print(swapped.V, al_mod.V)

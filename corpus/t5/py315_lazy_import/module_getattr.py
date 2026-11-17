# tier: 5
# features: py315, lazy_import, import, module_getattr
# expect: stdout
# Lazy from-imports go through a module-level __getattr__ on resolution.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("li_ga.py", "calls = []\ndef __getattr__(name):\n    if name.startswith('__'):\n        raise AttributeError(name)\n    calls.append(name)\n    if name == 'nope':\n        raise AttributeError(f'no {name}')\n    return name.upper()\n")
lazy from li_ga import alpha, beta, nope
print("li_ga" in sys.modules)
print(alpha)
print(sorted(set(sys.modules["li_ga"].calls)))
print(beta, sorted(set(sys.modules["li_ga"].calls)))
try:
    nope
except ImportError as exc:
    print(type(exc).__name__, exc.name, exc.name_from)
# A module that lazily imports another exposes the proxy through attribute access.
write("li_outer.py", "lazy import li_inner\n")
write("li_inner.py", "print('li_inner loads')\nV = 7\n")
import li_outer
print("li_inner" in sys.modules, type(li_outer.__dict__["li_inner"]).__name__)
print(li_outer.li_inner.V, type(li_outer.__dict__["li_inner"]).__name__)

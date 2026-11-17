# tier: 5
# features: py315, lazy_import, import, sys
# expect: stdout
# The lazy-imports filter decides per import whether laziness applies.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
for name in ("lf_a", "lf_b", "lf_c"):
    write(f"{name}.py", f"print('load {name}')\nV = '{name}'\n")
print(sys.get_lazy_imports_filter())
calls = []
def only_not_b(importer, name, fromlist):
    calls.append((importer, name, fromlist))
    return name != "lf_b"
sys.set_lazy_imports_filter(only_not_b)
print(sys.get_lazy_imports_filter() is only_not_b)
lazy import lf_a
lazy import lf_b
lazy from lf_c import V
print(calls)
print([type(globals()[n]).__name__ for n in ("lf_a", "lf_b", "V")])
print(V, lf_a.V)
sys.set_lazy_imports_filter(None)
print(sys.get_lazy_imports_filter())
for bad in (5, "name"):
    try:
        sys.set_lazy_imports_filter(bad)
    except (TypeError, ValueError) as exc:
        print(type(exc).__name__, exc)
def failing(importer, name, fromlist):
    raise RuntimeError("filter failed for " + name)
sys.set_lazy_imports_filter(failing)
try:
    exec("lazy import lf_x", {"__name__": "ns"})
except RuntimeError as exc:
    print("RuntimeError", exc)
sys.set_lazy_imports_filter(None)

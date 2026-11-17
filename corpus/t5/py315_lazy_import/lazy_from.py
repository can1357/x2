# tier: 5
# features: py315, lazy_import, import
# expect: stdout
# 'lazy from m import a, b as c' creates one proxy per name.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("lf_mod.py", "print('lf_mod loads')\nA = 'a'\nB = 'b'\nC = 'c'\n")
lazy from lf_mod import A, B as bee, C
print("bound", sorted(n for n in ("A", "bee", "C") if n in globals()))
print("types", [type(globals()[n]).__name__ for n in ("A", "bee", "C")])
print("loaded?", "lf_mod" in sys.modules, "lf_mod" in globals())
print("lazy_modules", "lf_mod" in sys.lazy_modules, "lf_mod.A" in sys.lazy_modules)
print("A ->", A)
print("types", [type(globals()[n]).__name__ for n in ("A", "bee", "C")])
print("bee ->", bee, "C ->", C)
print("types", [type(globals()[n]).__name__ for n in ("A", "bee", "C")])
print("module bound?", "lf_mod" in globals(), "lf_mod" in sys.modules)
print("lazy_modules", "lf_mod" in sys.lazy_modules, "lf_mod.A" in sys.lazy_modules)

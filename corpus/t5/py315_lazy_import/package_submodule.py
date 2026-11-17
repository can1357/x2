# tier: 5
# features: py315, lazy_import, import, packages
# expect: stdout
# 'lazy import pkg.sub' binds the top-level package name lazily.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("lpkg/__init__.py", "print('init lpkg')\nTOP = 'top'\n")
write("lpkg/sub.py", "print('init lpkg.sub')\nLEAF = 'leaf'\n")
write("lpkg/other.py", "print('init lpkg.other')\n")
lazy import lpkg.sub
print("bound names", "lpkg" in globals(), "sub" in globals())
print("loaded", "lpkg" in sys.modules, "lpkg.sub" in sys.modules)
print("lazy", "lpkg" in sys.lazy_modules, "lpkg.sub" in sys.lazy_modules)
print(lpkg.TOP)
print("loaded", "lpkg" in sys.modules, "lpkg.sub" in sys.modules)
print(lpkg.sub.LEAF)
print("other loaded", "lpkg.other" in sys.modules, hasattr(lpkg, "other"))
lazy import lpkg.other as oth
print("oth bound", type(globals()["oth"]).__name__)
print(oth.__name__, "lpkg.other" in sys.modules)

# tier: 5
# features: py315, lazy_import, import, packages
# expect: stdout
# Eager imports from a module whose globals are lazy resolve the proxies.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("re_a.py", "lazy import re_b\nlazy from re_c import C\nlazy import re_d\n__all__ = ['re_b', 'C', 'X']\nX = 1\n")
write("re_b.py", "print('load re_b')\nB = 2\n")
write("re_c.py", "print('load re_c')\nC = 3\n")
write("re_d.py", "print('load re_d')\nD = 4\n")
from re_a import re_b
print("from-import gives", type(globals()["re_b"]).__name__)
import re_a
print("C in module dict", type(re_a.__dict__["C"]).__name__)
from re_a import *
print("star gives", type(globals()["C"]).__name__, C)
print(sorted(k for k in vars(re_a) if not k.startswith("__")))
print("re_d" in dir(re_a), "re_d" in sys.modules)
print(hasattr(re_a, "re_d"), "re_d" in sys.modules)
print(type(re_a.__dict__["re_d"]).__name__)

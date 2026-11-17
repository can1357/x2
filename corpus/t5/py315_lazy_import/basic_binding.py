# tier: 5
# features: py315, lazy_import, import
# expect: stdout
# PEP 810: 'lazy import' binds a proxy; the module loads on first use.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("li_basic.py", "print('li_basic body runs')\nVALUE = 42\n")
print("before", "li_basic" in sys.modules)
lazy import li_basic
print("after statement", "li_basic" in sys.modules, "li_basic" in sys.lazy_modules)
print("proxy type", type(globals()["li_basic"]).__name__)
print("first use ->", li_basic.VALUE)
print("after use", "li_basic" in sys.modules, "li_basic" in sys.lazy_modules)
print("binding type", type(globals()["li_basic"]).__name__)
print("second use ->", li_basic.VALUE, li_basic is sys.modules["li_basic"])

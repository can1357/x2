# tier: 5
# features: py315, lazy_import, import, packages
# expect: stdout
# Relative lazy imports inside a package resolve against the package.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("rpkg/__init__.py", "lazy from . import helper\nlazy from .data import TABLE\nlazy import rpkg.deep.leaf\nprint('init rpkg')\ndef run():\n    return helper.twice(TABLE[-1])\n")
write("rpkg/helper.py", "print('load helper')\ndef twice(x):\n    return x * 2\n")
write("rpkg/data.py", "print('load data')\nTABLE = [1, 2, 3]\n")
write("rpkg/deep/__init__.py", "print('load deep')\n")
write("rpkg/deep/leaf.py", "print('load leaf')\nX = 'leaf'\n")
import rpkg
print(sorted(k for k in ("rpkg.helper", "rpkg.data", "rpkg.deep") if k in sys.modules))
print(rpkg.run())
print(sorted(k for k in ("rpkg.helper", "rpkg.data", "rpkg.deep") if k in sys.modules))
print(rpkg.rpkg.deep.leaf.X)
print(type(rpkg.__dict__["TABLE"]).__name__, type(rpkg.__dict__["helper"]).__name__)

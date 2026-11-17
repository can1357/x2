# tier: 3
# features: py315, lazy_import, uncaught
# expect: error: ZeroDivisionError
# An exception from a lazily imported module body propagates at first use.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
with open(os.path.join(tmp.name, "uc_divzero.py"), "w") as handle:
    handle.write("print('uc_divzero body')\nRATIO = 1 / 0\n")
lazy from uc_divzero import RATIO
print("statement ok")
print(RATIO)

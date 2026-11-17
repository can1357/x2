# tier: 3
# features: py315, lazy_import, uncaught
# expect: error: ImportCycleError
# A lazy import that refers to itself while loading ends the program.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
with open(os.path.join(tmp.name, "uc_cycle.py"), "w") as handle:
    handle.write("import __main__\nprint('uc_cycle body')\nX = __main__.uc_cycle\n")
lazy import uc_cycle
print("bound")
uc_cycle.X

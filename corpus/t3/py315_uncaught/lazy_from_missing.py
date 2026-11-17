# tier: 3
# features: py315, lazy_import, uncaught
# expect: error: ImportError
# 'lazy from' a module lacking the name raises ImportError at first use.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
with open(os.path.join(tmp.name, "uc_names.py"), "w") as handle:
    handle.write("print('uc_names body')\nPRESENT = 1\n")
lazy from uc_names import PRESENT, MISSING_NAME
print(PRESENT)
print(MISSING_NAME)

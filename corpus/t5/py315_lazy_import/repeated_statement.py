# tier: 5
# features: py315, lazy_import, control_flow
# expect: stdout
# A lazy import statement executed repeatedly rebinds a fresh proxy each time.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
with open(os.path.join(tmp.name, "rb_mod.py"), "w") as handle:
    handle.write("print('rb_mod loads')\nN = 1\n")
seen = []
for round_number in range(3):
    lazy import rb_mod
    seen.append(type(globals()["rb_mod"]).__name__)
    if round_number == 1:
        print("use in round", round_number, rb_mod.N)
    seen.append(type(globals()["rb_mod"]).__name__)
print(seen)
print(rb_mod.N, type(globals()["rb_mod"]).__name__)
del sys.modules["rb_mod"]
lazy import rb_mod
print("re-import after removal", rb_mod.N)

# tier: 5
# features: py315, lazy_import, import, control_flow
# expect: stdout
# Lazy imports are allowed in module-level if/with/for/while blocks.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
for name in ("bl_if", "bl_else", "bl_with", "bl_for", "bl_while"):
    write(f"{name}.py", f"print('load {name}')\nN = '{name}'\n")
import contextlib
if len(sys.argv) >= 1:
    lazy import bl_if
else:
    lazy import bl_else
with contextlib.nullcontext():
    lazy import bl_with
for _ in range(2):
    lazy import bl_for
count = 0
while count < 1:
    lazy import bl_while
    count += 1
names = ("bl_if", "bl_else", "bl_with", "bl_for", "bl_while")
print([n for n in names if n in globals()])
print([type(globals()[n]).__name__ for n in names if n in globals()])
print(any(n in sys.modules for n in names))
print(bl_with.N, bl_for.N, bl_while.N, bl_if.N)
print("bl_else" in sys.modules)

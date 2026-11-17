# tier: 5
# features: py315, lazy_import, import, scoping
# expect: stdout
# Loading any global name that holds a proxy reifies that name.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("ar_mod.py", "print('load ar_mod')\nV = 'v'\n")
lazy import ar_mod
alias = globals()["ar_mod"]
print("stored")
print(type(alias).__name__)
print(type(globals()["alias"]).__name__, type(globals()["ar_mod"]).__name__)
ar_mod
print(type(globals()["ar_mod"]).__name__, alias is ar_mod)
def read_global():
    global late
    return type(late).__name__
lazy import ar_mod as late
print(read_global(), type(globals()["late"]).__name__)
holder = {"p": globals()["late"]}
print(type(holder["p"]).__name__)

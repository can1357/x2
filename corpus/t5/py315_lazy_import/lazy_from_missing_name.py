# tier: 5
# features: py315, lazy_import, import, exceptions
# expect: stdout
# 'lazy from m import name' fails at first use when m lacks the name.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("li_names.py", "print('li_names loads')\nPRESENT = 1\n")
lazy from li_names import PRESENT, ABSENT
print(PRESENT)
try:
    ABSENT
except ImportError as exc:
    print(type(exc).__name__, exc.name, exc.name_from)
    print("cause:", exc.__cause__)
print(type(globals()["ABSENT"]).__name__, "li_names" in sys.modules)
# The module object gains the attribute later: resolution now succeeds.
sys.modules["li_names"].ABSENT = "added later"
print(ABSENT, type(globals()["ABSENT"]).__name__)

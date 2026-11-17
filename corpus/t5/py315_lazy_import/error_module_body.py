# tier: 5
# features: py315, lazy_import, import, exceptions
# expect: stdout
# An exception raised by the module body surfaces at first use, chained.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("li_bad.py", "print('li_bad body')\nraise ValueError('broken module')\n")
lazy import li_bad
print("bound")
for attempt in (1, 2):
    try:
        li_bad.x
    except ValueError as exc:
        print(attempt, type(exc).__name__, exc)
        print(attempt, "cause", type(exc.__cause__).__name__, exc.__cause__)
        print(attempt, "in sys.modules", "li_bad" in sys.modules)
write("li_bad2.py", "import li_bad\n")
lazy from li_bad2 import thing
try:
    thing
except ValueError as exc:
    print("indirect", exc, "| cause:", exc.__cause__)
def deep():
    return li_bad
try:
    deep()
except Exception as exc:
    print("from function", type(exc).__name__, exc)

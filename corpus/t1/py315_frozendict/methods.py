# tier: 1
# features: py315, frozendict, dict
# expect: stdout
# The read-only dict methods are present; mutators are absent.
fd = frozendict(a=1, b=None)
print(fd["a"], fd.get("a"), fd.get("b", 0), fd.get("zz"), fd.get("zz", "dflt"))
print(len(fd), len(frozendict()), bool(fd), bool(frozendict()))
print(fd.copy(), fd.copy() is fd)
print(frozendict(fd) is fd)
print(frozendict.fromkeys("xyz"), frozendict.fromkeys(range(3), 0))
print(type(frozendict.fromkeys("a")).__name__, fd.fromkeys(["k"], fd))
public = sorted(n for n in dir(frozendict) if not n.startswith("_"))
print(public)
print(sorted(n for n in dir(dict) if not n.startswith("_") and n not in public))
for name in ("update", "pop", "popitem", "clear", "setdefault", "__setitem__", "__delitem__"):
    print(name, hasattr(fd, name))
try:
    fd["missing"]
except KeyError as exc:
    print("KeyError", exc, repr(exc))
try:
    fd[[]]
except TypeError as exc:
    print("TypeError", exc)
print(fd.__getnewargs__(), type(fd.__getnewargs__()[0]).__name__)
print(frozendict.__class_getitem__(int), frozendict[str, list[int]])

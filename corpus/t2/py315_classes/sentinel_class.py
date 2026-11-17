# tier: 2
# features: py315, sentinel, type
# expect: stdout
# sentinel is a final builtin type with per-instance names.
print(sentinel, sentinel.__mro__, sentinel.__module__, sentinel.__name__)
for attempt in ("class", "type"):
    try:
        if attempt == "class":
            class Sub(sentinel):
                pass
        else:
            type("Sub", (sentinel,), {})
    except TypeError as exc:
        print(attempt, "TypeError", exc)
s = sentinel("MARK")
print(type(s) is sentinel, isinstance(s, sentinel), s.__name__, s.__module__)
print(sorted(n for n in vars(sentinel) if not n.startswith("__") or n in ("__name__", "__module__")))
try:
    s.extra = 1
except AttributeError as exc:
    print("AttributeError", exc)
try:
    s.__name__ = "other"
except AttributeError as exc:
    print("AttributeError", exc)
try:
    sentinel.new_attr = 1
except TypeError as exc:
    print("TypeError", exc)
print(type(s).__repr__(s), object.__eq__(s, s), s.__eq__(sentinel("MARK")))
print(sentinel.__call__ is type.__call__, callable(s))

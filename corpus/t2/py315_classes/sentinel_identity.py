# tier: 2
# features: py315, sentinel, dunders
# expect: stdout
# Sentinels compare by identity and are truthy.
A = sentinel("A")
A2 = sentinel("A")
print(A, A2, A == A, A == A2, A != A2, A is A)
print(bool(A), hash(A) == hash(A), {A: 1, A2: 2}[A], len({A, A2, A}))
print([A, A2].index(A2), [A].count(A2))
# Typical use: a default that cannot collide with user values.
MISSING = sentinel("MISSING")
def get(d, key, default=MISSING):
    value = d.get(key, MISSING)
    if value is MISSING:
        if default is MISSING:
            raise KeyError(key)
        return default
    return value
print(get({"a": None}, "a"), get({}, "a", 0))
try:
    get({}, "zz")
except KeyError as exc:
    print("KeyError", exc)
# The union operator builds a typing union.
u = A | None
print(u, type(u).__name__, u.__args__ == (A, type(None)))
print(int | A, (A | A2).__args__ == (A, A2))
print(A.__copy__() is A, A.__deepcopy__({}) is A)
print(A.__reduce__())
print(repr(sentinel("with space")), str(sentinel("")) == "")

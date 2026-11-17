import sys

sys.path.insert(0, sys.argv[1])
import t_strnum as m

S = m.S
print([c.__name__ for c in S.__mro__], "__add__" in S.__dict__, S.__add__, S.__mul__)
cases = [
    ("S + X", lambda: S("a") + m.X()),
    ("X + S", lambda: m.X() + S("a")),
    ("S * X", lambda: S("ab") * m.X()),
    ("S + list", lambda: S("a") + [1]),
    ("S + str", lambda: S("a") + "b"),
    ("S + int", lambda: S("a") + 1),
    ("list + S", lambda: [1] + S("a")),
    ("int + S", lambda: 1 + S("a")),
    ("S * int", lambda: S("ab") * 2),
    ("int * S", lambda: 2 * S("ab")),
    ("S * list", lambda: S("ab") * [2]),
    ("S.__add__", lambda: S("a").__add__([1])),
    ("str + S", lambda: "b" + S("a")),
]
for label, run in cases:
    try:
        print(label, repr(run()))
    except Exception as e:
        print(label, "!!", type(e).__name__, e)
x = S("a")
x += m.X()
print("+=", repr(x))
x = S("a")
x *= 2
print("*=", repr(x))


class P(S):
    pass


for label, run in [("P + X", lambda: P("a") + m.X()), ("P + str", lambda: P("a") + "b")]:
    try:
        print(label, repr(run()))
    except Exception as e:
        print(label, "!!", type(e).__name__, e)

# tier: 1
# features: py315, frozendict, match
# expect: stdout
# Mapping patterns match frozendicts; class patterns tell them apart.
def describe(obj):
    match obj:
        case dict():
            return "dict"
        case frozendict({"kind": "pt", "x": x, "y": y}):
            return f"point {x},{y}"
        case {"kind": kind, **rest}:
            return f"kind {kind} rest {rest} {type(rest).__name__}"
        case frozendict():
            return "other frozendict"
        case _:
            return "no match"
print(describe({"kind": "pt", "x": 1, "y": 2}))
print(describe(frozendict(kind="pt", x=1, y=2)))
print(describe(frozendict(kind="box", w=3)))
print(describe(frozendict(w=3)))
print(describe(frozendict()))
print(describe([("kind", "pt")]))
match frozendict(a=1, b=2):
    case {"a": 1}:
        print("partial mapping match")
match frozendict({1: "one"}):
    case {1.0: v}:
        print("numeric key", v)

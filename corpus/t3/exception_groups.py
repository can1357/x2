# tier: 3
# features: exceptions, exception-groups, except-star
# expect: stdout
def raiser():
    raise ExceptionGroup("batch", [ValueError("v1"), TypeError("t1"), ValueError("v2"),
                                   ExceptionGroup("nested", [KeyError("k")])])


try:
    raiser()
except* ValueError as group:
    print("values:", [str(e) for e in group.exceptions], group.message)
except* (TypeError, KeyError) as group:
    print("others:", repr(group))

try:
    try:
        raiser()
    except* TypeError:
        print("handled types only")
except ExceptionGroup as rest:
    print("left over:", repr(rest))

eg = ExceptionGroup("g", [ValueError(1), OSError(2)])
match, rest = eg.split(ValueError)
print(repr(match), repr(rest))
print(repr(eg.subgroup(lambda e: isinstance(e, OSError))))
try:
    raise ValueError("plain")
except* ValueError as group:
    print("plain wrapped:", repr(group))
try:
    ExceptionGroup("bad", [])
except ValueError as e:
    print("ValueError:", e)

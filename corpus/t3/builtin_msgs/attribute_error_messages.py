# tier: 3
# features: exceptions, attributes, messages
# expect: stdout
class C:
    __slots__ = ("a",)

for target, name in [(1, "foo"), ("s", "lower2"), (C(), "a"), (C(), "b"), (None, "x"), (C, "zz"), ([], "push")]:
    try:
        getattr(target, name)
    except AttributeError as error:
        print("AttributeError:", error)
try:
    C().b = 1
except AttributeError as error:
    print("AttributeError:", error)
try:
    (1).real = 2
except AttributeError as error:
    print("AttributeError:", error)
try:
    del C().a
except AttributeError as error:
    print("AttributeError:", error)

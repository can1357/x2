# tier: 3
# features: exceptions, exception_groups
# expect: stdout
eg = ExceptionGroup("top", [ValueError("a"), ExceptionGroup("inner", [TypeError("b"), ValueError("c")])])
print(repr(eg.split(ValueError)[0]))
match, rest = eg.split(lambda e: isinstance(e, TypeError))
print(repr(match), repr(rest))
print(repr(eg.subgroup(KeyError)), eg.derive([1 and KeyError("x")]).message)
for args in [("m", []), ("m", [1]), (1, [ValueError()]), ("m",)]:
    try:
        ExceptionGroup(*args)
    except (TypeError, ValueError) as error:
        print(type(error).__name__ + ":", error)
print(type(BaseExceptionGroup("b", [ValueError()])).__name__)
print(type(BaseExceptionGroup("b", [KeyboardInterrupt()])).__name__)
try:
    ExceptionGroup("x", [KeyboardInterrupt()])
except TypeError as error:
    print("TypeError:", error)

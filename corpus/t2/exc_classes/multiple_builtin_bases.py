# tier: 2
# features: exceptions, inheritance
# expect: stdout
class LookupAndValue(LookupError, ValueError):
    pass

class KeyAndAttr(KeyError, AttributeError):
    pass

for cls in [LookupAndValue, KeyAndAttr]:
    print([k.__name__ for k in cls.__mro__])
try:
    raise LookupAndValue("both")
except ValueError as error:
    print("caught as ValueError:", error, isinstance(error, LookupError))
try:
    raise KeyAndAttr("k")
except AttributeError as error:
    print("caught as AttributeError:", repr(error), str(error))
try:
    class Bad(KeyError, OSError):
        pass
except TypeError as error:
    print("TypeError:", error)

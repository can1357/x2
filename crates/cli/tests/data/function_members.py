# RUN: %tiers %s
# STDOUT: plain plain None {} ()
# STDOUT: Says hello. {'x': <class 'int'>, 'return': <class 'str'>} T
# STDOUT: renamed Outer.renamed now documented 2
# STDOUT: documented documented Says hello. 7
# STDOUT: made gen
# STDOUT: {'y': <class 'float'>} None
# STDOUT: {'y': <class 'float'>}
# STDOUT: {}
# STDOUT: ('round', None) ('round', 2) floor ceil trunc <x> <y>
# STDOUT: [3, 2, 1] 5
# STDOUT: late fmt:z
# STDOUT: True
# STDOUT: type object doesn't define __round__ method
# STDOUT: True False
# Function members kept out of line (their defaults derive from the code) and special
# methods without a type slot (found through the method cache) behave as in CPython.

import math
import operator


def plain(a, b=1):
    return a + b


def documented():
    """Says hello."""


def annotated(x: int) -> str:
    return str(x)


def generic[T](x: T) -> T:
    return x


print(plain.__name__, plain.__qualname__, plain.__doc__, plain.__annotations__, plain.__type_params__)
print(documented.__doc__, annotated.__annotations__, generic.__type_params__[0].__name__)

plain.__name__ = "renamed"
plain.__qualname__ = "Outer.renamed"
plain.__doc__ = "now documented"
print(plain.__name__, plain.__qualname__, plain.__doc__, plain(1))


def donor():
    """donor doc"""
    return 7


documented.__code__ = donor.__code__
print(documented.__name__, documented.__qualname__, documented.__doc__, documented())


def gen():
    yield 1


gen.__name__ = "made"
print(gen().__name__, gen().__qualname__)

annotated.__annotations__ = {"y": float}
print(annotated.__annotations__, annotated.__annotate__)
annotated.__annotate__ = None
print(annotated.__annotations__)
del plain.__annotations__
print(plain.__annotations__)


class Number:
    def __init__(self, value):
        self.value = value

    def __round__(self, digits=None):
        return ("round", digits)

    def __floor__(self):
        return "floor"

    def __ceil__(self):
        return "ceil"

    def __trunc__(self):
        return "trunc"

    def __format__(self, spec):
        return f"<{spec}>"

    def __reversed__(self):
        return iter([3, 2, 1])

    def __length_hint__(self):
        return 5


n = Number(1)
print(round(n), round(n, 2), math.floor(n), math.ceil(n), math.trunc(n), format(n, "x"), f"{n:y}")
print(list(reversed(n)), operator.length_hint(n))


class Later:
    pass


Later.__round__ = lambda self, digits=None: "late"
Later.__format__ = lambda self, spec: "fmt:" + spec
print(round(Later()), format(Later(), "z"))
del Later.__format__
later = Later()
print(format(later, "") == object.__format__(later, ""))
try:
    round(object())
except TypeError as error:
    print(error)


class Meta(type):
    def __instancecheck__(cls, value):
        return value == 42


class Checked(metaclass=Meta):
    pass


print(isinstance(42, Checked), isinstance(1, Checked))

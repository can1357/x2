# tier: 6
# features: pep695, typing, cpython_suite
# expect: stdout
# A generic class header mangles only its own type parameters (CPython's
# ste_mangled_names), also inside lambdas and comprehensions in its bases; MRO errors name
# classes by __name__ (test_type_params).
from typing import Generic

def make_base(arg):
    class Base:
        __arg__ = arg
    return Base

class __Base:
    def __init_subclass__(cls, **kwargs):
        cls.kwargs = kwargs

class Derived[T](__Base, __kwarg=1):
    pass

print(Derived.__bases__[0].__name__, Derived.__bases__[1] is Generic, Derived.kwargs)

class __X:
    pass

class Y[T: __X, __U](make_base(lambda: __X), make_base(lambda: (lambda: __X)),
                     make_base([__X for _ in (1,)]), make_base(__X for _ in (1,))):
    pass

T, U = Y.__type_params__
print(T.__bound__ is __X, U.__name__)
print(Y.__bases__[0].__arg__() is __X, Y.__bases__[1].__arg__()() is __X)
print(Y.__bases__[2].__arg__ == [__X], list(Y.__bases__[3].__arg__) == [__X])
try:
    class My[X](object): ...
except TypeError as error:
    print(error)

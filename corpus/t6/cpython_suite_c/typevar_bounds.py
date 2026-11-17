# tier: 6
# features: typing, cpython_suite
# expect: stdout
# TypeVar bounds go through typing._type_check; ParamSpec keeps its bound as given;
# NoDefault pickles and documents itself; _typing._ConstEvaluator's name (test_typing).
import pickle
from typing import NoDefault, Optional, ParamSpec, TypeAliasType, TypeVar, Union

def show(thunk):
    try:
        print(repr(thunk()))
    except TypeError as error:
        print("TypeError:", error)

show(lambda: TypeVar("X", bound=Optional))
show(lambda: TypeVar("X", bound=Union))
show(lambda: TypeVar("X", bound=(1, 2)))
show(lambda: TypeVar("X", bound="int").__bound__)
show(lambda: TypeVar("X", bound=None).__bound__)
show(lambda: TypeVar("X", bound=int).__bound__)
show(lambda: ParamSpec("P").__bound__)
show(lambda: ParamSpec("P", bound=[int, str]).__bound__)
show(lambda: ParamSpec("P", bound="int").__bound__)
show(lambda: type(NoDefault).__doc__)
show(lambda: NoDefault.__reduce__())
show(lambda: pickle.loads(pickle.dumps(NoDefault)) is NoDefault)
evaluator = TypeAliasType("A", int).evaluate_value
show(lambda: (type(evaluator).__module__, type(evaluator).__qualname__))
show(lambda: type(evaluator)())

# tier: 6
# features: builtins, len, dir, type, import
# expect: stdout
# Small divergences from test_builtin: hugely negative __len__, module __dir__
# through __dict__, dir() over a dict-subclass locals mapping, __firstlineno__
# dropped when __module__ changes, and path separators in module names.
import sys
import types


class HugeNegativeLen:
    def __len__(self):
        return -sys.maxsize - 10


for obj in (HugeNegativeLen(),):
    try:
        len(obj)
    except (ValueError, OverflowError) as error:
        print(type(error).__name__, error)


class Foo(types.ModuleType):
    __dict__ = 8


try:
    dir(Foo("foo"))
except TypeError as error:
    print("TypeError", error)


class D(dict):
    def keys(self):
        return list("zyx")


print(eval("dir()", {}, D()))

A = type("A", (), {"__firstlineno__": 42})
print(A.__dict__["__firstlineno__"])
A.__module__ = "testmodule"
print("__firstlineno__" in A.__dict__, A.__module__)

for name in ("/", "a/b", "./"):
    try:
        __import__(name)
        print(name, "imported")
    except ImportError as error:
        print(name, type(error).__name__)

# tier: 6
# features: types, typing, builtin_functions, cpython_suite
# expect: stdout
# Function __globals__/__builtins__/__closure__ are member descriptors (types.py derives
# MemberDescriptorType from them); a GenericAlias is not a class for issubclass (its
# __bases__ is not forwarded); ascii() returns an ASCII repr unchanged (test_types,
# test_typing, test_str).
import collections.abc, types

FunctionType = type(lambda: 0)
for name in ("__globals__", "__builtins__", "__closure__", "__code__", "__defaults__"):
    print(name, type(FunctionType.__dict__[name]).__name__)
print(types.MemberDescriptorType is type(FunctionType.__globals__))
for typ in (list[int], tuple[int, str], collections.abc.Callable[..., None]):
    for args in ((typ, object), (typ, type), (typ, typ), (object, typ)):
        try:
            print(issubclass(*args))
        except TypeError as error:
            print("TypeError:", error)
    print(isinstance(typ, object), hasattr(typ, "__bases__"))

class StrSubclass(str):
    pass
class WithRepr:
    def __init__(self, value):
        self.value = value
    def __repr__(self):
        return self.value
for value in (StrSubclass("abc"), WithRepr("<abc>"), WithRepr(StrSubclass("<abc>")),
              WithRepr("<\U0001f40d>"), WithRepr(StrSubclass("<\U0001f40d>"))):
    result = ascii(value)
    print(repr(result), type(result).__name__)

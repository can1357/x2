# tier: 2
# features: py315, generic_alias, type
# expect: stdout
# type[...] is a types.GenericAlias (CPython special-cases `type` itself); a metaclass is not
# subscriptable; generic classes subscript through typing._generic_class_getitem.
import typing
alias = type[int]
print(alias, type(alias).__name__, alias.__origin__, alias.__args__)
print(type[int, str], repr(type[int] | None), type[int] == type[int])
def make(cls: type[int]) -> type[str]:
    return str
print(make.__annotations__)
class Meta(type):
    pass
try:
    Meta[int]
except TypeError as exc:
    print("TypeError", exc)
print(list[int], dict[str, int], tuple[int, ...], set[bytes], frozenset[int])
T = typing.TypeVar("T")
class Box(typing.Generic[T]):
    pass
print(Box[int], type(Box[int]).__name__, typing.get_origin(Box[int]) is Box)
class Pep695[U]:
    pass
print(Pep695[str], type(Pep695[str]).__name__, Pep695.__orig_bases__ if hasattr(Pep695, "__orig_bases__") else None)
print(typing.Generic.__name__, typing.Generic.__qualname__, typing.Generic.__module__)
try:
    typing.Generic[int]
except TypeError as exc:
    print("TypeError", exc)

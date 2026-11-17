# tier: 6
# features: py315, typing
# expect: stdout
# typing.TypeForm (PEP 747) and typing.disjoint_base, new in 3.15.
import typing
from typing import TypeForm, disjoint_base
print(TypeForm, TypeForm[int], TypeForm[list[str]], TypeForm[int | None])
print(TypeForm(int), TypeForm("anything"), TypeForm(None))
try:
    TypeForm[int, str]
except TypeError as exc:
    print("TypeError", exc)
try:
    isinstance(int, TypeForm)
except TypeError as exc:
    print("TypeError", exc)
def cast[T](typ: TypeForm[T], value: object) -> T:
    return value
print(cast(int, 3), cast.__annotations__["typ"], typing.get_origin(TypeForm[int]), typing.get_args(TypeForm[int]))
@disjoint_base
class Left:
    pass
@disjoint_base
class Right:
    pass
print(Left.__disjoint_base__, getattr(object, "__disjoint_base__", "absent"))
class Both(Left, Right):
    pass
print([c.__name__ for c in Both.__mro__])
print(hasattr(typing, "no_type_check_decorator"), "TypeForm" in typing.__all__, "disjoint_base" in typing.__all__)
print(repr(typing.NoExtraItems), type(typing.NoExtraItems).__name__)

# tier: 5
# features: type_params, pep696, typing
# expect: stdout
# typing passes __typing_prepare_subst__ the list _unpack_args builds; a defaulted TypeVar
# fills the missing argument (pip's rich hit this through A[T][str]).
from typing import Callable, Generic, ParamSpec, TypeVar, TypeVarTuple, Unpack
T = TypeVar('T')
D = TypeVar('D', default=int)
class A(Generic[T, D]): pass
print(A[T][str])
try:
    print(A[T, D][bytes])
except TypeError as error:
    print('TypeError', error)
print(T.__typing_prepare_subst__(A[T, D], [str, float]))
try:
    print(D.__typing_prepare_subst__(A[T, D], [str]))
except TypeError as error:
    print('TypeError', error)
print(D.__typing_prepare_subst__(A[T, D], (str,)))
try:
    T.__typing_prepare_subst__(A[T, D], [])
except TypeError as error:
    print('TypeError', error)
P = ParamSpec('P')
Q = ParamSpec('Q', default=[int])
class B(Generic[T, P]): pass
print(B[T, P][str, [int, bytes]])
print(P.__typing_prepare_subst__(B[T, P], [str, [int]]))
class C(Generic[P]): pass
print(C[[int, str]], C[int, str])
class E(Generic[T, Q]): pass
print(E[T, Q][str])
Ts = TypeVarTuple('Ts')
class F(Generic[T, Unpack[Ts]]): pass
print(F[T, Unpack[Ts]][int, str, bytes])
print(Ts.__typing_prepare_subst__(F[T, Unpack[Ts]], [int, str, bytes]))
Vs = TypeVarTuple('Vs', default=Unpack[tuple[int, str]])
Ws = TypeVarTuple('Ws', default=Unpack[tuple[int, ...]])
class G(Generic[T, Unpack[Vs]]): pass
class H(Generic[T, Unpack[Ws]]): pass
print(G[int], H[int], G[int, bytes])
print(Vs.__typing_prepare_subst__(G[T, Unpack[Vs]], (int,)))
print(Ws.__typing_prepare_subst__(H[T, Unpack[Ws]], [int]))
print(Ts.__typing_prepare_subst__(F[T, Unpack[Ts]], (int, str)))

# tier: 6
# features: symtable, annotations, pep695
# expect: stdout
from _walk import dump

dump('''
x: int = 1
y: "str"
def f(a: int, *b: str, c: list[int] = [], **d: dict) -> float:
    local: int = 2
class K:
    field: list[K]
    if x:
        cond: int
    def m(self) -> K: ...
type Alias[T] = list[T]
class G[T: int, *Ts, **P = [int]](list[T]):
    def g[U: (str, bytes)](self, u: U) -> T: ...
def h[V = int](v: V) -> V:
    return v
''')
print("--- future")
dump('''
from __future__ import annotations
def f(a: int) -> str: ...
class K:
    v: int
''')

# tier: 6
# features: py315, functools
# expect: stdout
# singledispatchmethod in 3.15 accepts non-descriptor callables and staticmethods.
from functools import singledispatchmethod, lru_cache, reduce, partial
class Formatter:
    @singledispatchmethod
    def fmt(self, arg):
        return f"object {arg!r}"
    @fmt.register
    def _(self, arg: int):
        return f"int {arg}"
    @fmt.register
    @staticmethod
    def _(arg: str):
        return f"str {arg}"
    @fmt.register(list)
    @classmethod
    def _(cls, arg):
        return f"list via {cls.__name__} {len(arg)}"
f = Formatter()
print(f.fmt(1), f.fmt("s"), f.fmt([1, 2]), f.fmt(1.5))
print(Formatter.fmt(f, 2))
class Callable:
    def __call__(self, *args):
        return f"callable got {len(args)} args"
class WithCallable:
    @singledispatchmethod
    def go(self, arg):
        return "default"
    go.register(bytes, Callable())
print(WithCallable().go(b"x"), WithCallable().go(1))
try:
    lru_cache(5)(1)
except TypeError as exc:
    print("TypeError", exc)
try:
    lru_cache()(None)
except TypeError as exc:
    print("TypeError", exc)
print(lru_cache(maxsize=2)(abs).cache_info())
try:
    reduce(lambda a, b: a + b, [])
except TypeError as exc:
    print("TypeError", exc)
print(reduce(lambda a, b: a * b, [], 1), reduce(max, [3, 9, 2]))

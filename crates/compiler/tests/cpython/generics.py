def generic_function():
    def first[T](items: list[T]) -> T:
        return items[0]
    def bounded[T: int, *Ts, **P](x: T, *args: *Ts) -> T:
        return x
    def constrained[T: (int, str) = int](x=1, *, y=2):
        return x, y
    async def agen[T](x: T):
        return x
    return first, bounded, constrained, agen


def generic_class(base):
    class Box[T](base):
        def get(self) -> T:
            return self.value
    class Pair[K, V = int]:
        pass
    return Box, Pair


def type_aliases():
    type Alias = list[int]
    type Generic[T] = dict[str, T]
    type WithDefault[T = int, *Ts = *tuple[int]] = tuple[T, *Ts]
    return Alias, Generic, WithDefault

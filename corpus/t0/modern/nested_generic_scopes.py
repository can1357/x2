def outer[T](item: T):
    type Alias[U] = tuple[T, U]
    class Inner[V]:
        value: tuple[T, V]
    def inner[W](arg: W) -> tuple[T, W]:
        return item, arg
    return Inner, inner

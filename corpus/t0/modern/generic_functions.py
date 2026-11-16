def identity[T](value: T, /) -> T:
    return value
def invoke[**P, R](fn: Callable[P, R], *args: P.args, **kwargs: P.kwargs) -> R:
    return fn(*args, **kwargs)
def pack[*Ts](*items: *Ts) -> tuple[*Ts]:
    return items

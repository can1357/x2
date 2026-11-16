type Variadic[*Ts = *tuple[int, str]] = tuple[*Ts]
type Parameters[**P = [int, str]] = Callable[P, int]
type AnyParameters[**P = ...] = Callable[P, str]
def variadic[*Ts = *tuple[int]](*args: *Ts):
    return args

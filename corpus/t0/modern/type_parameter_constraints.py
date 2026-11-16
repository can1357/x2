def constrained[T: (str, bytes)](value: T) -> T:
    return value
class Choice[T: (int, str,)]:
    value: T
type Selected[T: (int, str)] = tuple[T]

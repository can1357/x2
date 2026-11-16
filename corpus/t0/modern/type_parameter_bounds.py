def bounded[T: Base](value: T) -> T:
    return value
class Container[T: package.Base]:
    value: T
type Bounded[T: (Base | Other)] = list[T]

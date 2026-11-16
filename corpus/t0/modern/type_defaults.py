type Defaulted[T = int] = list[T]
type Bounded[T: Base = Concrete] = T
type Constrained[T: (str, bytes) = str] = T
class Box[T = str]:
    value: T

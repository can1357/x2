type Lazy[T] = tuple[T, Later, Factory(1)]
type Comprehended = tuple(item for item in values)
type Conditional = Left if condition else Right
type Function = lambda value: value
Later = int

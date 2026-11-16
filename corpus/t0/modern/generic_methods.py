class Box[T]:
    item: T
    def map[U](self, fn: Callable[[T], U]) -> U:
        return fn(self.item)
    def get(self) -> T:
        return self.item

class Namespace:
    item = int
    type Alias[T] = tuple[item, T]
    value: item
    def method[T: item](self, value: T) -> T:
        return value

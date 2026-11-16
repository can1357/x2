async def convert[T](value: T) -> T:
    return await operation(value)
class AsyncBox[T]:
    async def get[U](self, fallback: U) -> T | U:
        return fallback

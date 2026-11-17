# tier: 2
# features: bytes, bytearray, buffer, index
# expect: stdout
# bytes(x) and bytearray(x) treat x as a size only when its __index__ works: a TypeError
# from __index__ falls back to the buffer protocol or iteration (numpy float arrays);
# other exceptions propagate.
class Buffered:
    def __index__(self):
        raise TypeError("no index")
    def __buffer__(self, flags):
        return memoryview(b"xyz")
class BadValue:
    def __index__(self):
        raise ValueError("bad")
    def __buffer__(self, flags):
        return memoryview(b"xyz")
class Iterable:
    def __index__(self):
        raise TypeError("no index")
    def __iter__(self):
        return iter([1, 2])
class Neither:
    def __index__(self):
        raise TypeError("no index")
class Sized:
    def __index__(self):
        return 3
    def __buffer__(self, flags):
        return memoryview(b"xyz")
class Big:
    def __index__(self):
        raise OverflowError("big")
for cls in (Buffered, BadValue, Iterable, Neither, Sized, Big):
    for maker in (bytes, bytearray):
        try:
            print(cls.__name__, maker.__name__, repr(maker(cls())))
        except Exception as exc:
            print(cls.__name__, maker.__name__, type(exc).__name__, exc)
for value in (0, 2, -1, 2**100):
    try:
        print(value, bytes(value), bytearray(value))
    except Exception as exc:
        print(value, type(exc).__name__, exc)

# tier: 6
# features: bytes, bytearray, pep688
# expect: stdout
src = bytes(range(256)) * 300
arr = bytearray(src)
print(len(bytes(arr)), bytes(arr) == src, len(bytearray(src)), bytearray(src) == arr)
for n in (0, 1, 2, 17):
    print(bytes(bytearray(src[:n])), bytearray(src[:n]), bytearray(bytearray(src[:n])))

# Re-initialising an array from itself or another array.
a = bytearray(b'hello')
a.__init__(a)
print(a)
b = bytearray(b'abc')
b.__init__(bytearray(b'xyz123'))
print(b, len(b))
b.__init__(b'')
print(b)
b.__init__(b'tail')
b += b'!'
print(b)

# A pinned array cannot be re-initialised.
c = bytearray(b'pin')
view = memoryview(c)
try:
    c.__init__(b'other')
except BufferError as e:
    print('pinned', e)
view.release()
c.__init__(b'other')
print(c)

# Subclasses keep their overrides.
class B(bytes):
    def __bytes__(self):
        return b'from __bytes__'
    def __buffer__(self, flags):
        return memoryview(b'from __buffer__')

class A(bytearray):
    def __buffer__(self, flags):
        return memoryview(b'array __buffer__')

print(bytes(B(b'raw')), bytearray(B(b'raw')), bytes(A(b'raw')), bytearray(A(b'raw')))

class SubArray(bytearray):
    pass

class SubBytes(bytes):
    pass

print(type(SubBytes(arr)).__name__, SubBytes(arr)[:4], SubArray(src)[:3], type(SubArray(src)).__name__)
print(bytes(arr) == arr, bytearray(src) == src)
try:
    bytearray(src, 'utf-8')
except TypeError as e:
    print('encoding', e)

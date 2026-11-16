# tier: 6
# features: bytes_methods, bytearray, append, extend, insert, pop, remove, reverse, copy, clear
# expect: stdout
x = bytearray(b"abcd")
x.append(255)
x.extend(b"ef")
x.insert(-1, 88)
print(x)
print(x.pop(), x.pop(0))
x.remove(88)
x.reverse()
print(x)
y = x.copy()
x.clear()
print(x, y)
try:
    x.append(256)
except ValueError as e:
    print(type(e).__name__)

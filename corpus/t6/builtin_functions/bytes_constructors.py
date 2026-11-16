# tier: 6
# features: builtin_functions, builtins, bytes_constructors, print, bytes, bytearray, type
# expect: stdout
print(bytes(3), bytearray(3))
print(bytes([0, 255]), bytearray("é", "utf-8"))
try:
    bytes("abc")
except TypeError as e:
    print(type(e).__name__)
try:
    bytearray(-1)
except ValueError as e:
    print(type(e).__name__)

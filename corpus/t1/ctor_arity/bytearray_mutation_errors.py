# tier: 1
# features: bytearray, methods, errors
# expect: stdout
ba = bytearray(b"abc")
for call in [lambda: ba.append(256), lambda: ba.append("a"), lambda: ba.extend([1, "x"]),
             lambda: ba.insert(0, -1), lambda: ba.remove(122), lambda: ba.pop(10),
             lambda: bytearray().pop(), lambda: ba.__setitem__(0, 300),
             lambda: ba.__setitem__(slice(0, 1), 5), lambda: ba.__setitem__(slice(0, 3, 2), b"x")]:
    try:
        print(repr(call()))
    except (TypeError, ValueError, IndexError) as error:
        print(type(error).__name__ + ":", error)
print(ba)
ba[0:1] = b"XYZ"
ba[::2] = b"1234"[:len(ba[::2])]
del ba[-1:]
print(ba, ba.pop(), ba)

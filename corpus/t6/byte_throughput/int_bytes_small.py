# tier: 6
# features: int, from_bytes, to_bytes
# expect: stdout
# int.from_bytes/to_bytes of small values: boundaries, signedness, byte orders, subclasses
# and the arbitrary-precision fallback next to the fast path.


def attempt(fn, *args, **kwargs):
    try:
        return fn(*args, **kwargs)
    except Exception as error:
        return f'{type(error).__name__}: {error}'


samples = [bytes(range(1, n + 1)) for n in range(18)]
samples += [b'\xff' * n for n in range(18)] + [b'\x80' + b'\x00' * 15, b'\x7f' + b'\xff' * 15]
for data in samples:
    print(len(data), [int.from_bytes(data, order, signed=signed)
                      for order in ('little', 'big') for signed in (False, True)])
print(int.from_bytes(b''), int.from_bytes(b'\x01\x02'), int.from_bytes(b'\x01\x02', 'little'))


class B(bytes):
    pass


class I(int):
    pass


class Order(str):
    pass


print(int.from_bytes(B(b'\x01\x02'), 'big'), I.from_bytes(b'\x01\x02', 'big'), type(I.from_bytes(b'\x05')).__name__)
print(bool.from_bytes(b'\x01'), int.from_bytes(bytearray(b'\x01\x00'), 'little'), int.from_bytes(memoryview(b'\x02'), 'big'))
print(int.from_bytes(b'\x01\x00', Order('little')), int.from_bytes([1, 2, 3], 'big'))
for order in ('Little', 'bi', 'big ', 'littlE', '', None, b'big', 1):
    print(repr(order), attempt(int.from_bytes, b'\x01', order))
    print(repr(order), attempt((5).to_bytes, 1, order))

values = [0, 1, -1, 127, 128, -128, -129, 255, 256, 32767, 32768, -32768, -32769, 2**31 - 1, 2**31,
          -2**31, 2**32 - 1, 2**32, 2**47, -2**47, 2**48, 2**62, -2**62, 2**63 - 1, -2**63, 2**63,
          2**64 - 1, 2**64, 2**127 - 1, -2**127, 2**128 - 1, True, False]
for value in values:
    row = []
    for length in (0, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17):
        for signed in (False, True):
            row.append(attempt(value.to_bytes, length, 'big', signed=signed))
            row.append(attempt(value.to_bytes, length, byteorder='little', signed=signed))
    print(value, row)
print((5).to_bytes(), I(300).to_bytes(2, 'big'), attempt((300).to_bytes), attempt((1).to_bytes, -1, 'big'))
print(attempt((-1).to_bytes, 8, 'big'), attempt((1).to_bytes, length=2, byteorder='little', signed=True))

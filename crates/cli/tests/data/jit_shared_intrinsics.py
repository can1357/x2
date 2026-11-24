def text_ops(text, start, code):
    out = None
    for _ in range(50):
        out = (text.startswith('ab', start), text.endswith('ab', start), text.find(':', start),
               chr(code), ord(text[-1]))
    return out


assert text_ops('zab:xab', 1, 233) == (True, True, 3, 'é', 98)
assert text_ops('ab', -99, 0) == (True, True, -1, '\x00', 98)
assert text_ops('ab', 99, 255) == (False, False, -1, 'ÿ', 98)
assert text_ops('😀:Ω', -2, 0x1f600) == (False, False, 1, '😀', 937)
assert 'abc'.startswith(('x', 'a')) and not 'abc'.startswith('', 4)


def bits(x):
    total = 0
    for i in range(64):
        n = x + i
        total += n.bit_length() + (n & -n).bit_length() - 1
    return total


# At zero the low-bit expression is -1, not a word width.
def expected_bits(x):
    return sum((len(bin(abs(n))) - 2 + len(bin(n & -n)) - 3) if n else -1 for n in range(x, x + 64))


for x in (1, -32, -(1 << 46), 1 << 70):
    assert bits(x) == expected_bits(x)


def classify(n, obj):
    for _ in range(50):
        result = n.is_integer(), isinstance(obj, list)
    return result


assert classify(5, []) == (True, True)
assert classify(1.5, ()) == (False, False)
assert classify(-0.0, []) == (True, True)
assert classify(float('inf'), None) == (False, False)
assert classify(float('nan'), []) == (False, True)
assert classify(2**100, 0) == (True, False)
print('shared intrinsics ok')

# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# STDOUT: (True, '0x1000000000000000000000000000000000000000000000000000000000000123456789abcdef', 2414858223)
# STDOUT: (True, '0x1000000000000000000000000000000000000000000000000000000000000123456789abcdef', 0)
# STDOUT: ["unsupported operand type(s) for |: 'float' and 'int'", "unsupported operand type(s) for &: 'float' and 'int'", "unsupported operand type(s) for ^: 'float' and 'int'"]
# STDOUT: (True, 286331152)
# STDOUT: (True, 286331152)

def test_bool_fresh():
    orig = (1 << 300) + 0x123456789abcdef
    snap = int(hex(orig), 16)
    mask = (1 << 200) + 0xfedcba987654321
    acc = 0
    for x in [False] * 7:
        acc ^= (orig | x) + mask
        acc ^= (x | orig) + mask
        acc ^= (orig ^ x) | mask
        acc ^= (x ^ orig) | mask
        acc ^= (orig + x) + mask
        acc ^= (x + orig) + mask
        acc ^= (orig << x) | mask
    return (orig == snap, hex(orig), acc & 0xffffffff)

def test_bool_inplace_chain():
    orig = (1 << 300) + 0x123456789abcdef
    snap = int(hex(orig), 16)
    mask = (1 << 200) + 0xfedcba987654321
    big = (1 << 200) + 1
    acc = 0
    for x in [big, big, big, big, big, False]:
        acc ^= ((x | x) | orig) + mask
        acc ^= ((x & x) | orig) ^ mask
    return (orig == snap, hex(orig), acc & 0xffffffff)

def test_swap_typeerror():
    a = (1 << 300) + 1
    b = (1 << 200) + 2
    msgs = []
    for x in [a, a, a, a, a, 1.5]:
        try:
            _ = x | (a ^ b)
        except TypeError as e:
            msgs.append(str(e))
    for x in [a, a, a, a, a, 1.5]:
        try:
            _ = x & (a | b)
        except TypeError as e:
            msgs.append(str(e))
    for x in [a, a, a, a, a, 1.5]:
        try:
            _ = x ^ (a & b)
        except TypeError as e:
            msgs.append(str(e))
    return msgs

def test_exact_identities():
    orig = (1 << 300) + 0x123456789abcdef
    snap = int(hex(orig), 16)
    mask = (1 << 200) + 0xfedcba987654321
    zero = 0
    neg1 = -1
    one = 1
    acc = 0
    for _ in range(7):
        acc ^= (orig | zero) + mask
        acc ^= (orig & neg1) + mask
        acc ^= (orig ^ zero) + mask
        acc ^= (orig + zero) + mask
        acc ^= (orig << zero) + mask
        acc ^= (orig | orig) + mask
        acc ^= (orig & orig) + mask
        acc ^= (orig | ~neg1) + mask
        acc ^= (orig & ~zero) + mask
        acc ^= ((orig << zero) | zero) + mask
        acc ^= ((zero << one) | orig) + mask
    return (orig == snap, acc & 0xffffffff)

class MyInt(int):
    def __ror__(self, other):
        return other
    def __or__(self, other):
        return other

class ROrBox:
    def __init__(self, target):
        self.target = target
    def __ror__(self, other):
        return self.target

def test_subclass_and_custom_dunder():
    orig = (1 << 300) + 0x123456789abcdef
    snap = int(hex(orig), 16)
    mask = (1 << 200) + 0xfedcba987654321
    big = (1 << 200) + 1
    sub = MyInt(0)
    box = ROrBox(orig)
    acc = 0
    for x in [big, big, big, big, big, sub, box]:
        acc ^= (orig | x) + mask
    for x in [big, big, big, big, big, sub]:
        acc ^= (x | orig) + mask
    return (orig == snap, acc & 0xffffffff)

print(test_bool_fresh())
print(test_bool_inplace_chain())
print(test_swap_typeerror())
print(test_exact_identities())
print(test_subclass_and_custom_dunder())

# tier: 1
# features: int, hash, str, int-boundary
# expect: stdout
# Text, hashing and conversions of ints between 2**46 and 2**128.
import pickle
M = 2**61 - 1
values = [2**46, 2**46 + 1, 2**61 - 2, 2**61 - 1, 2**61, 2**62, 2**63 - 1, 2**63,
          2**64 - 1, 2**64, 2**64 + 1, 10**19, 10**19 - 1, 10**20, 2**127 - 1, 2**127,
          2**128 - 1, 2**128, 10**38, 10**39]
for v in values:
    for x in (v, -v):
        h = x % M if x > 0 else -((-x) % M)
        assert hash(x) == (-2 if h == -1 else h), x
        assert int(str(x)) == x and int(repr(x), 10) == x
        assert int(hex(x), 16) == x and int(oct(x), 0) == x and int(bin(x), 0) == x
        assert pickle.loads(pickle.dumps(x)) == x
        assert int(f" {x}\n") == x
    print(v, -v, hex(v), oct(-v), f"{v:_}", f"{-v:>25}", f"{v:x}", f"{v:,}")
    print(str(v)[::7], len(str(v)), format(v, "e"), v.bit_length())
print(hash(-(2**61 - 1) - 1) == -2, hash(2**61 - 1) == 0, hash(-(2**61)) == -1 - 1)
print(int("9223372036854775808"), int("-9223372036854775809"), int("18446744073709551616"))
print(int("170141183460469231731687303715884105728"), int("-" + "9" * 38), int("9" * 39))
print(int("0x" + "f" * 16, 0), int("1_0000_0000_0000_0000_0000", 0), int("-0b1" + "0" * 64, 0))
print(int("zzzzzzzzzzzzz", 36), int("-1" + "0" * 30, 2), int("   +18446744073709551615  "))
print(str(-(2**127)), repr(2**127 - 1), "%d %x %o" % (2**64, 2**63, -(2**63)))
for bad in ["9" * 30 + "x", "0x", "1__0" + "0" * 20]:
    try:
        int(bad, 0)
    except ValueError as e:
        print("ValueError", e)
print(float(2**63 + 1025), float(-(2**64) + 1), float(2**127), float(2**53 + 1))
print((2**63).__index__(), (2**64).__trunc__(), (2**64).conjugate(), (2**64).as_integer_ratio())
print(sum([2**62, 2**62, 2**62, 2**62]), max(2**63, 2**64 - 1), min(-(2**63), 2**46))
print(int("0" * 70 + "12345"), int("1" * 70), int("0b" + "1" * 127, 0), int("0b1" + "_0" * 128, 0), int("-" + "0" * 80))

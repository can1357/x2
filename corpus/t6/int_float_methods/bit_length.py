# tier: 6
# features: int_float_methods, int, bit_length
# expect: stdout
for n in [0, 1, -1, 2**46-1, 2**46, -2**46-1, 2**130+3]:
    print(n, n.bit_length())

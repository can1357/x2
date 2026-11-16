# tier: 6
# features: int_float_methods, int, float, complex, conjugate
# expect: stdout
for x in [2**100, 1.5, -0.0, 2+3j, -2j]:
    print(type(x.conjugate()).__name__, x.conjugate(), x.real, x.imag)

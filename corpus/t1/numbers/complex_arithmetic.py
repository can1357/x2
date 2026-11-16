# tier: 1
# features: numbers, complex
# expect: stdout
a = 2 + 3j
b = 1 - 2j
print(a + b, a - b, a * b, a / b, a ** 2)
print(a.real, a.imag, a.conjugate(), bool(0j))

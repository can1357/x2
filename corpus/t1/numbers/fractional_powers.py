# tier: 1
# features: numbers, float, complex
# expect: stdout
print(16 ** 0.5, 27 ** (1 / 3), 4 ** -0.5)
z = (-4) ** 0.5
print(type(z).__name__, round(z.real, 12), round(z.imag, 12))

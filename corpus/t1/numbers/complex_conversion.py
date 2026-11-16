# tier: 1
# features: numbers, complex
# expect: stdout
print(complex("  (1+2j)  "), complex("-j"), complex(2, -3))
print(complex(2 + 3j, 4 + 5j))
print(1 + 0j == 1 == 1.0)

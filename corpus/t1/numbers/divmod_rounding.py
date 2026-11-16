# tier: 1
# features: numbers, float, bigint
# expect: stdout
print(divmod(1.0, 0.1))
print(1.0 // 0.1, 1.0 % 0.1)
print(divmod(2**100 + 7, 13))

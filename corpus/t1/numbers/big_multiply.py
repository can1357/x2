# tier: 1
# features: numbers, int, bigint
# expect: stdout
n = 2**80 + 1
print(n * n)
print((n * n) // n, (n * n) % n)
print((n * 0), n - n)

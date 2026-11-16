# tier: 1
# features: numbers, int, bigint
# expect: stdout
n = -2**46 - 1
print(n, n + 1, n - 1)
print(-n, abs(n), ~n)

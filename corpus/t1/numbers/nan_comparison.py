# tier: 1
# features: numbers, float
# expect: stdout
n = float("nan")
print(n == n, n != n, n < 1, n > 1, n <= n, n >= n)
print(bool(n), str(n), repr(n), n + 1)

# tier: 1
# features: numbers, int, float, bigint
# expect: stdout
n = 2**53
print(n == float(n), n + 1 == float(n + 1))
print(n + 1 > float(n), -n - 1 < float(-n))
print(10**1000 > float("inf"), -10**1000 < -float("inf"))

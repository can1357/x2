# tier: 1
# features: functions, recursion
# expect: stdout
def fact(n):
    if n <= 1:
        return 1
    return n * fact(n - 1)
print(fact(0), fact(7))

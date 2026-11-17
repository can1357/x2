# tier: 1
# features: functions, recursion
# expect: stdout
def fact(n, acc=1):
    return acc if n <= 1 else fact(n - 1, acc * n)

def ackermann(m, n):
    if m == 0:
        return n + 1
    if n == 0:
        return ackermann(m - 1, 1)
    return ackermann(m - 1, ackermann(m, n - 1))

print(fact(20), fact(0), fact(25))
print([ackermann(2, n) for n in range(4)])
def depth(n):
    try:
        return depth(n + 1)
    except RecursionError:
        return n > 100
print(depth(0))

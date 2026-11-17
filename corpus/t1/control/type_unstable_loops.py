# tier: 1
# features: loops, mixed_numeric, jit
# expect: stdout
def alternate(n):
    x = 0
    for i in range(n):
        if i & 1:
            x = x + 1.5
        else:
            x = int(x) + 1
    return x
def flip(n):
    flag = False
    count = 0
    for i in range(n):
        flag = not flag
        if flag:
            count += i
    return flag, count
def period3(n):
    v = 0
    kinds = []
    for i in range(n):
        if i % 3 == 0:
            v = 1
        elif i % 3 == 1:
            v = 2.5
        else:
            v = 'abc'[i % 2]
        if i > n - 4:
            kinds.append(type(v).__name__)
    return v, kinds
def drift(n):
    acc = 0
    for i in range(n):
        acc = acc + 1 if i < n // 2 else acc + 0.25
    return acc
def big_switch(n):
    x = 1
    for i in range(n):
        x = x * 3 if i % 2 else x // 2 + 2**62
    return x % 1000003
for n in (0, 1, 2, 7, 3000):
    print(n, alternate(n), flip(n), period3(n), drift(n), big_switch(n))

def f(n):
    w = 0
    while n:
        globals()
        w = n * (1 << 45)
        n -= 1
    return w


print(f(300))

N = 200000

def d(i):
    x = i * 2
    raise ValueError(x)

def c(i):
    y = i + 1
    return d(i)

def b(i):
    z = i - 1
    return c(i)

def a(i):
    w = i
    return b(i)

def main():
    n = 0
    for i in range(N):
        try:
            a(i)
        except ValueError:
            n += 1
    print(n)

main()

N = 3000000

def make():
    n = 0
    def inc():
        nonlocal n
        n += 1
        return n
    return inc

def main():
    inc = make()
    for _ in range(N):
        inc()
    print(inc())

main()

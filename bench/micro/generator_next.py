N = 400000

def lcg(seed):
    while True:
        seed = (1103515245 * seed + 12345) % 2147483648
        yield seed

def main():
    rng0 = lcg(0)
    rng1 = lcg(1)
    s = 0
    for i in range(N):
        s += next(rng0) % 1000 - next(rng1) % 1000
    print(s)

main()

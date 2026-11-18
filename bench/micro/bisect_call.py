from bisect import bisect

N = 2000000

def main():
    probs = [0.3029549426680, 0.5009432431601, 0.6984905497992, 1.0]
    seed = 42
    values = []
    for i in range(1000):
        seed = (seed * 3877 + 29573) % 139968
        values.append(seed / 139968.0)
    total = 0
    for i in range(N // 1000):
        for value in values:
            total += bisect(probs, value)
    print(total)

main()

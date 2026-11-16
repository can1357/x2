N = 1000000

def main():
    t = 0
    for i in range(N):
        s = f"{i}:{i * 2:>8}|{'x' if i & 1 else 'y'}"
        t += len(s)
    print(t)

main()

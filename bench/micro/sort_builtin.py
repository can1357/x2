N = 150

def main():
    data = [(i * 7919) % 10007 for i in range(10000)]
    t = 0
    for _ in range(N):
        t += sorted(data)[5000] + max(data) + sum(data)
    print(t)

main()

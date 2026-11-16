N = 2000000

def main():
    d = {}
    for i in range(N):
        k = i % 1000
        d[k] = d.get(k, 0) + 1
    print(len(d), d[7])

main()

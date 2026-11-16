N = 3000000

def main():
    s = 0
    for _ in range(N // 1000):
        a = []
        for i in range(1000):
            a.append(i)
        for i in range(len(a)):
            s += a[i]
    print(s)

main()

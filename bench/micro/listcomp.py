N = 6000

def main():
    s = 0
    for _ in range(N):
        s += len([x * 2 for x in range(1000) if x & 1])
    print(s)

main()

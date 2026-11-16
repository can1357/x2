N = 1000000

def main():
    n = 0
    for i in range(N):
        try:
            if i & 1:
                raise ValueError(i)
        except ValueError:
            n += 1
    print(n)

main()

N = 10000 << 10

def main():
    flags = [True] * N
    flags[0] = flags[1] = False
    i = 2
    while i * i < N:
        if flags[i]:
            flags[i * i:N:i] = [False] * ((N - 1 - i * i) // i + 1)
        i += 1
    print(flags.count(True))

main()

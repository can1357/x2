# tier: 7
# features: kernel, while, int
# expect: stdout
def main():
    n = 193
    s = 0
    i = 0
    while i < n:
        s += 1
        i += 1
    print(s)


main()

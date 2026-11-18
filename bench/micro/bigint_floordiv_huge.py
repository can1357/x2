N = 4

def main():
    den = 3 ** 210000
    num = 7 ** 236000
    s = 0
    for i in range(N):
        s += (num + i * den) // den
    print(s.bit_length(), s % 1000003)

main()

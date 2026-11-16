N = 4000000

def main():
    a, b = 0, 1
    for _ in range(N):
        a, b = b, (a + b) % 1000003
    print(a)

main()

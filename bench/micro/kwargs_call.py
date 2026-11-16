N = 2000000

def f(a, b=2, *, c=3):
    return a + b + c

def main():
    s = 0
    for i in range(N):
        s += f(i, c=1)
    print(s)

main()

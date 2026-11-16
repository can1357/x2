N = 4000000

def f(x):
    return x + 1

def main():
    s = 0
    for i in range(N):
        s = f(s)
    print(s)

main()

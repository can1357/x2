# tier: 7
# features: kernel, recursion, int
# expect: stdout
def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)


def main():
    print(fib(12))


main()

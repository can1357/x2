N = 3000000

def gen(n):
    for i in range(n):
        yield i * i

def main():
    print(sum(gen(N)))

main()

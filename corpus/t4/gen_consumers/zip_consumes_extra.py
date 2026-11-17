# tier: 4
# features: generators, zip
# expect: stdout
def gen(name, n):
    for i in range(n):
        print(name, "yields", i)
        yield i
    print(name, "done")

a, b = gen("a", 3), gen("b", 2)
print(list(zip(a, b)))
print("left over from a:", list(a))
print(list(zip(gen("c", 1), gen("d", 5))))
print(list(map(lambda x, y: x + y, gen("e", 2), gen("f", 3))))

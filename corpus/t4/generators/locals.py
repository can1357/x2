# tier: 4
# features: generators, locals
# expect: stdout
def g():
    total = 0
    for i in range(4):
        total += i
        yield i, total
print(list(g()))

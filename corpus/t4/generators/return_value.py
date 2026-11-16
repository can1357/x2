# tier: 4
# features: generators, return
# expect: stdout
def g():
    yield 1
    return 2**80
x = g()
print(next(x))
for _ in range(2):
    try: next(x)
    except StopIteration as e: print(e.value)

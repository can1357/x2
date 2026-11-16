# tier: 4
# features: generators, exhausted
# expect: stdout
def g():
    yield 1
x = g()
print(list(x))
for value in [None, 9]:
    try: x.send(value)
    except StopIteration as e: print(type(e).__name__, e.value)

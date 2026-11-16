# tier: 4
# features: generators, finally
# expect: stdout
def g():
    try: yield 1
    finally: yield 2
x = g()
print(list(x))

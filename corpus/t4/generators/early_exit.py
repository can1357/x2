# tier: 4
# features: generators, early
# expect: stdout
def g():
    n = 0
    try:
        while True:
            yield n
            n += 1
    finally: print('closed')
x = g()
for n in x:
    print(n)
    if n == 2: break
print(next(x))
x.close()

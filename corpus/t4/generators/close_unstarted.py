# tier: 4
# features: generators, close
# expect: stdout
def g():
    try:
        print('body')
        yield 1
    finally: print('finally')
x = g()
print(x.close())
print(next(x, 'empty'))

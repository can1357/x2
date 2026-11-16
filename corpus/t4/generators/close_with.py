# tier: 4
# features: generators, close
# expect: stdout
class C:
    def __enter__(self): print('enter')
    def __exit__(self, t, v, tb): print('exit', t.__name__)
def g():
    with C(): yield 1
x = g()
print(next(x))
x.close()

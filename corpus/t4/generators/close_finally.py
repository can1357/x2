# tier: 4
# features: generators, close
# expect: stdout
def g():
    try: yield 'open'
    finally: print('cleanup')
x = g()
print(next(x))
print(x.close())
print(x.close())

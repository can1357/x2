# tier: 4
# features: generators, send
# expect: stdout
def g():
    print((yield 'a'))
    yield 'b'
x = g()
print(x.send(None))
print(x.send(None))
x.close()

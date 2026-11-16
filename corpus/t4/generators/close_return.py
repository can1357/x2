# tier: 4
# features: generators, close
# expect: stdout
def g():
    try: yield 1
    except GeneratorExit: return 'closed'
x = g()
print(next(x))
print(x.close())

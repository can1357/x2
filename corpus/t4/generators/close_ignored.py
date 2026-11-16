# tier: 4
# features: generators, close
# expect: stdout
def g():
    try: yield 1
    except GeneratorExit: yield 2
x = g()
print(next(x))
try: x.close()
except Exception as e: print(type(e).__name__)
print(next(x, 'done'))

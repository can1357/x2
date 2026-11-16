# tier: 4
# features: generators, unstarted
# expect: stdout
def g():
    try:
        print('body')
        yield 1
    except ValueError: print('caught')
x = g()
try: x.throw(ValueError('x'))
except Exception as e: print(type(e).__name__)
print(next(x, 'done'))

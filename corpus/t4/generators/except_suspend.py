# tier: 4
# features: generators, except
# expect: stdout
def g():
    try: raise ValueError('x')
    except ValueError:
        yield 'caught'
        try: raise
        except Exception as e: yield type(e).__name__
print(list(g()))

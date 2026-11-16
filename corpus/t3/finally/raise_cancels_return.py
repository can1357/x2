# tier: 3
# features: finally
# expect: stdout
def f():
    try: return 'lost'
    finally: raise LookupError('cleanup')
try: print(f())
except LookupError as e: print(e.args)

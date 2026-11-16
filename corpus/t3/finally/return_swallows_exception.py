# tier: 3
# features: finally
# expect: stdout
def f():
    try: raise ValueError('hidden')
    finally: return 'survived'
print(f())

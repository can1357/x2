# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self): return (1, (2, 3))
    def __exit__(self, *args): print('exit')
with Manager() as (a, (b, c)): print(a, b, c)

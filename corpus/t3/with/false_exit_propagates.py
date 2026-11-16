# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self): pass
    def __exit__(self, *args): return 0
try:
    with Manager(): raise ValueError('x')
except ValueError as e: print(e.args)

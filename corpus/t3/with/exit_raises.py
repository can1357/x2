# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self): pass
    def __exit__(self, *args): raise TypeError('exit')
try:
    with Manager(): raise ValueError('body')
except TypeError as e: print(e.args, type(e.__context__).__name__)

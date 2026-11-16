# tier: 3
# features: with
# expect: stdout
class Manager:
    def __enter__(self): print('class enter')
    def __exit__(self, *args): print('class exit')
m = Manager()
m.__enter__ = lambda: print('wrong enter')
m.__exit__ = lambda *args: print('wrong exit')
with m: print('body')

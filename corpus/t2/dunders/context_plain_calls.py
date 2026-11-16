# tier: 2
# features: dunders
# expect: stdout
class C:
    def __enter__(self): print('enter'); return 7
    def __exit__(self, typ, value, tb): print(typ is None, value, tb); return True
c = C(); print(c.__enter__()); print(c.__exit__(None, None, None))

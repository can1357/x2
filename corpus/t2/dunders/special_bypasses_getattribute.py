# tier: 2
# features: dunders
# expect: stdout
class C:
    def __getattribute__(self, name): print('get', name); return object.__getattribute__(self, name)
    def __len__(self): return 4
print(len(C()))

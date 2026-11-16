# tier: 2
# features: dunders
# expect: stdout
class C:
    def __bool__(self): print('bool'); return False
    def __len__(self): print('len'); return 3
print(bool(C()))

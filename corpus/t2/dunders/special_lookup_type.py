# tier: 2
# features: dunders
# expect: stdout
class C:
    def __len__(self): return 3
c = C(); c.__len__ = lambda: 8
print(c.__len__(), len(c))
C.__len__ = lambda self: 5
print(c.__len__(), len(c))

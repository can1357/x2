# tier: 4
# features: iterators
# expect: stdout
class S:
    def __len__(self): return 3
    def __getitem__(self, n): return n + 10
print(list(reversed(S())))

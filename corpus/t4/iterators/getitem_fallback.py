# tier: 4
# features: iterators
# expect: stdout
class S:
    def __getitem__(self, n):
        print('index', n)
        if n == 2: raise IndexError
        return n * 3
print(list(S()))

# tier: 2
# features: dunders
# expect: stdout
class C:
    def __getitem__(self, i):
        print('index', i)
        if i == 3: raise IndexError
        return i * 2
print(list(C()))

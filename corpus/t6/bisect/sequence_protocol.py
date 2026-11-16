# tier: 6
# features: bisect
# expect: stdout
from bisect import bisect_left
class Seq:
    def __len__(self): return 4
    def __getitem__(self, i):
        print('get', i)
        return i * 2
print(bisect_left(Seq(), 3))

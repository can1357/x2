# tier: 2
# features: dunders, getitem, slicing
# expect: stdout
class Seq:
    def __getitem__(self, key):
        if isinstance(key, slice):
            return ("slice", key.start, key.stop, key.step)
        if isinstance(key, tuple):
            return ("tuple", len(key))
        return ("index", key)
    def __setitem__(self, key, value):
        print("set", key, value)
    def __delitem__(self, key):
        print("del", key)

s = Seq()
print(s[1], s[1:2], s[::3], s[1:2, 3], s[...], s[:, None])
s[0] = "x"
s[1:3] = "y"
del s[::2]
del s[1, 2]
print(s[-1:], s[:-1:-1])

# tier: 4
# features: jit, slices
# expect: stdout
# A slice expression makes a new slice object at every evaluation: a Python `__getitem__`
# that keeps its keys in a hot loop sees distinct objects with equal parts.


class Keeper:
    def __init__(self):
        self.keys = []

    def __getitem__(self, key):
        self.keys.append(key)
        return 0


def run(n):
    k = Keeper()
    for i in range(n):
        k[1:2]
        k[::-1]
        k[i:2]
        k[0, ::2]
    keys = k.keys
    same = sum(keys[j] is keys[j + 4] for j in range(len(keys) - 4))
    equal = sum(keys[j] == keys[j + 4] for j in range(len(keys) - 4))
    return len(keys), same, equal


print(run(3000))

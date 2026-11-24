# tier: 6
# features: collections, dict
# expect: stdout
from collections import defaultdict
def count(d, keys):
    for k in keys:
        d[k] += 1
    return d

# The miss arm inserts only once, even when a hot hit guard retrains the
# loop. Neither an overflowing immediate nor a new factory may be bypassed.
mapping = defaultdict(int)
count(mapping, list(range(2500)) + list(range(2500)) * 5)
print(len(mapping), sorted(set(mapping.values())))
mapping.default_factory = lambda: 20
mapping[250] = 2**46 - 1
count(mapping, [249, 250, 2501] * 500)
print([mapping[k] for k in (249, 250, 2501)] == [506, 2**46 + 499, 520])

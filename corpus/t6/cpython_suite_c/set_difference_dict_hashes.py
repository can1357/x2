# tier: 6
# features: set_methods, cpython_suite
# expect: stdout
# set operations with an exact dict use the dict's stored hashes (test_set
# test_do_not_rehash_dict_keys).
class H(int):
    count = 0
    def __hash__(self):
        H.count += 1
        return int.__hash__(self)

d = dict.fromkeys(map(H, range(10)))
start = H.count
for op in (set, frozenset, lambda d: set(d).difference(d), lambda d: set(d) - set(),
           lambda d: dict.fromkeys(set(d))):
    op(d)
print(H.count - start)
s = set(range(20))
s.difference_update(d)
print(sorted(s), H.count - start)
print(sorted(set(range(5)).difference({1: 0, 3: 0})))

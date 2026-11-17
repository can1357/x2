# tier: 6
# features: dict, reversed
# expect: stdout
# Reverse dict iterators raise when the keys change under them at the same
# size (test_dict.test_reversed_dict_keys_changed_during_iteration).
d = dict.fromkeys(range(10))
for i in range(7):
    del d[i]
iterators = (reversed(d), reversed(d.keys()), reversed(d.values()), reversed(d.items()))
for it in iterators:
    print(next(it))
d.clear()
d.update(dict.fromkeys(range(10)))
for i in range(3, 10):
    del d[i]
for it in iterators:
    try:
        print(list(it))
    except RuntimeError as error:
        print("RuntimeError", error)
e = {"a": 1, "b": 2}
r = reversed(e)
print(next(r), e.__len__())
e["c"] = 3
try:
    next(r)
except RuntimeError as error:
    print("RuntimeError", error)
print(list(reversed({1: 2, 3: 4}.items())))

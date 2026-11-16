# tier: 1
# features: control, del
# expect: stdout
a = [0, 1, 2, 3, 4]
del a[-1]
print(a)
del a[::2]
print(a)
d = {'a': 1, 'b': 2}
del d['a']
print(d)
try:
    del d['missing']
except KeyError as e:
    print(type(e).__name__)

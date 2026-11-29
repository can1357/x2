# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --jit-hotloop=4 %s

from rows import row, first, second, jsKeys, tag
from gc import collect
keys = row.keys()
row[first] = 1
row['x'] = ['live']
collect()
assert list(row.items()) == [('x', ['live']), (first, 1)]
row['1'] = 2
row['y'] = 3
tag()
assert list(keys) == ['x', first, '1', 'y', second]
assert jsKeys() and len(row) == 5 and row.copy() == row
assert row.popitem() == (second, 4) and row.pop(first) == 1
assert list(row.values()) == [['live'], 2, 3]

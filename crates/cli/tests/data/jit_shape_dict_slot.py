# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_dict_slot.py.out

def exchange(row, value):
    old = row['field']
    row['field'] = value
    return old


for n in range(60):
    first = {'field': n, 'tail': 2}
    second = {'field': -n, 'tail': 3}
    assert exchange(first, 7) == n
    assert exchange(second, 9) == -n
    assert first['field'] == 7 and second['field'] == 9

# A stale entry index must not overwrite the other field, even after reinsertion.
del first['field']
try:
    exchange(first, 11)
except KeyError as error:
    assert error.args == ('field',)
else:
    raise AssertionError('deleted field read from cache')
first['field'] = 13
assert exchange(first, 11) == 13 and list(first.values()) == [2, 11]


class Shadow:
    active = False

    def __hash__(self):
        return hash('field')

    def __eq__(self, other):
        return self.active and other == 'field'


# A keys version does not tell us whether a collision will call user equality.
shadow = Shadow()
row = {shadow: 'first', 'field': 'second'}
for n in range(60):
    exchange(row, n)
shadow.active = True
assert exchange(row, 'replaced') == 'first'
assert list(row.values()) == ['replaced', 59]


class Logged(dict):
    def __getitem__(self, key):
        return 'override'

    def __setitem__(self, key, value):
        super().__setitem__('other', value)


subclass = Logged(field=1)
assert exchange(subclass, 42) == 'override' and subclass == {'field': 1, 'other': 42}
print('dict slot guards ok')

# tier: 7
# features: slicing, lists, jit
# expect: stdout


def flip(items, start, stop):
    saved = items[start:stop]
    items[start:stop] = items[start:stop][::-1]
    return saved


def prefix(items, n):
    for _ in range(n):
        items[:5] = items[:5][::-1]
    return items


def resized(n):
    items = []
    alias = items
    for i in range(n):
        items.append(i)
        saved = alias[:]
        alias[:5] = alias[:5][::-1]
        alias[:5] = alias[:5][::-1]
        assert saved == items and saved is not items
        if len(items) > 6:
            items.pop(0)
    return items


def tuple_copy(items, key):
    return items[key]


class LoggedList(list):
    reads = 0
    writes = 0

    def __getitem__(self, key):
        self.reads += 1
        return super().__getitem__(key)

    def __setitem__(self, key, value):
        self.writes += 1
        super().__setitem__(key, value)


for _ in range(240):
    data = [0, 1, 2, 3, 4, 5, 6]
    assert flip(data, -6, 20) == [1, 2, 3, 4, 5, 6]
    assert data == [0, 6, 5, 4, 3, 2, 1]
    assert flip(data, 5, 1) == []
    assert flip(data, -100, -100) == []
    assert flip(data, 0, True) == [0]
    assert prefix(data, 12) == [0, 6, 5, 4, 3, 2, 1]
    assert tuple_copy(tuple(data), slice(1, 4)) == (6, 5, 4)
    assert tuple_copy(tuple(data), slice(5, 0, -2)) == (2, 4, 6)
    short = tuple(data[:3])
    assert tuple_copy(short, slice(0, 3)) is short

print(resized(200))
logged = LoggedList([0, 1, 2, 3, 4, 5, 6])
print(prefix(logged, 21), logged.reads, logged.writes)

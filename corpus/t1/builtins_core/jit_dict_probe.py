# tier: 1
# features: dicts, jit
# expect: stdout


def churn(d, keys, refill=None):
    total = 0
    for i in range(160):
        if i == 80 and refill is not None:
            d.clear()
            d.update(refill)
        k = keys[i % len(keys)]
        total += d[k]
        d[k] = d[k] + 2
        assert d.get(k) == d[k]
        del d[k]
        assert k not in d
        d[k] = total % 127
    return total, len(d), [d[k] for k in keys], list(d)[-len(keys):]


# All these ints initially land in the same bucket; deleting before reinserting leaves
# dummies ahead of still-live keys. The wider table starts with a different index width.
colliding = (8192, 4096, 2048, 1024, 512, 0, -512, -4096)
numbers = {k: i for i, k in enumerate(reversed(colliding))}
wide = dict(numbers)
wide.update((i + 10000, i) for i in range(400))
print(churn(dict(numbers), colliding))
print(churn(dict(numbers), colliding, wide))
print(churn(dict(wide), colliding, numbers))

# Equal numeric keys may have different tags; the existing key keeps its insertion slot.
points = (1, 512, 0, -1, -2)
print(churn(dict.fromkeys(points, 1), points))
print(churn(dict.fromkeys((True, 512.0, False, -1.0, -2), 2), points))


class Name(str):
    __hash__ = str.__hash__

    def __eq__(self, other):
        return str.__eq__(self, other)


names = tuple("name-" + str(i) for i in range(12))
print(churn(dict.fromkeys(names, 3), names))
print(churn(dict.fromkeys((Name(k) for k in names), 4), names))
print(churn(dict.fromkeys((k.encode().decode() for k in names), 5), names))

# Deletion of a present key is inline in a hot loop, but a later absent key still raises.
def delete(d, keys):
    for k in keys:
        del d[k]


try:
    delete(dict.fromkeys(colliding), colliding + (13,))
except KeyError as exc:
    print(exc.args)

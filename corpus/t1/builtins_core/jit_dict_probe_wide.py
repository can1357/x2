# tier: 1
# features: dicts, jit
# expect: stdout


def churn(d, keys):
    total = 0
    for k in keys:
        v = d[k]
        assert k in d
        d[k] = v + 1
        total += d.get(k)
        del d[k]
        assert k not in d
        d[k] = v + 2
    return total


p = (1 << 61) - 1
# Equal initial buckets, positive and negative multiples, -1 hash remapping,
# and the full signed word at the edges; wider integers must still work.
keys = [3*p + 2, 2*p + 2, p + 2, p, -p, -p - 1, -2*p - 1,
        -3*p + 1, (1 << 63) - 1, -(1 << 63), 1 << 80]
d = dict.fromkeys(keys, 0)
print(churn(d, keys * 80), sum(d.values()), list(d) == keys)
# Different objects equal to the stored keys: a same-hash nonidentity cannot be
# treated as a miss. Repeat with a float equal to an exactly representable int.
copies = [int(str(k)) for k in keys]
print(churn(d, copies * 40), len(d))
key = 1 << 60
print(churn({float(key): 7}, [key] * 100))


class Replaces(int):
    __hash__ = int.__hash__

    def __eq__(self, other):
        d.clear()
        d[other] = 73
        return False


# A colliding stored key can run Python and replace the whole table. A generated
# probe must leave before the lookup or any store/delete uses a stale entry.
d = {Replaces(key): -1}
print(churn(d, [key] * 100), list(d.items()))

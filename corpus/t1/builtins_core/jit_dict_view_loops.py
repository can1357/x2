# tier: 1
# features: dicts, jit
# expect: stdout
# Loops over `keys()`, `values()` and `items()` of exact dicts (str keys and general keys,
# with deleted entries) in hot loops, the row unpacked or kept, and a dict that changes size
# or keys while it is iterated.


def views(n):
    total = 0
    kept = None
    for r in range(n):
        ints = {i: i * r for i in range(12)}
        strs = {"k" + str(i): i for i in range(9)}
        for i in range(0, 12, 3):
            del ints[i]
        del strs["k4"]
        for key, value in ints.items():
            total += key + value
        for key, value in strs.items():
            total += len(key) + value
        for key in strs:
            total += len(key)
        for key in ints.keys():
            total += key
        for value in strs.values():
            total += value
        for row in ints.items():
            kept = row
        total += kept[0]
    return total, kept


def changing(n):
    errors = []
    for r in range(n):
        d = {i: i for i in range(6)}
        try:
            for key, value in d.items():
                if r % 50 == 49 and key == 3:
                    d[100 + r] = 0
        except RuntimeError as e:
            errors.append(str(e))
        e = {i: i for i in range(6)}
        try:
            for key in e:
                if r % 70 == 69 and key == 2:
                    del e[0]
                    e[200] = 1
        except RuntimeError as e:
            errors.append(str(e))
    return len(errors), sorted(set(errors))


print(views(400))
print(changing(400))

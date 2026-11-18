# tier: 1
# features: quickening, dicts
# expect: stdout


class Key:
    def __hash__(self):
        return 7

    def __eq__(self, other):
        return other == 7


def lookups(mapping, keys):
    found = []
    for key in keys:
        found.append(mapping.get(key, "-") if key in mapping else mapping.get(key, "?"))
    return found


def stores(mapping, keys):
    for index, key in enumerate(keys):
        mapping[key] = index
    return mapping


built = {"k%d" % i: i for i in range(40)}
keys = ["k%d" % (i % 45) for i in range(200)]
print(sum(1 for value in lookups(built, keys) if value == "?"))
stores(built, keys)
print(built["k3"], built["k39"], len(built))
for i in range(0, 40, 3):
    del built["k%d" % i]
stores(built, ["k%d" % i for i in range(40)])
print(list(built.items())[:4], len(built))
mixed = {1: "int", "k1": "str", 2.0: "float", Key(): "key"}
for _ in range(30):
    probes = [mixed.get(1.0), mixed.get(True), mixed.get(2), mixed.get("k1"), mixed.get(7)]
    mixed[7] = "seven"
print(probes, len(mixed))
long_keys = {"x" * 40 + str(i): i for i in range(20)}
print([long_keys["x" * 40 + str(i)] for i in range(0, 20, 5)])
for _ in range(30):
    long_keys["x" * 40 + "3"] = -3
print(long_keys["x" * 40 + "3"], len(long_keys))

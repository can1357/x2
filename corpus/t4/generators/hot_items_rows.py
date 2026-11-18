# tier: 4
# features: generators, dicts, unpacking
# expect: stdout


def pairs(mapping):
    for key, value in mapping.items():
        sent = yield key + ":" + str(value)
        if sent is not None:
            yield ("sent", sent, key)


def joined(mapping):
    return ",".join(key + "=" + str(value) for key, value in mapping.items())


def enumerated(items):
    for index, item in enumerate(items):
        yield index * 10 + item


data = {"k%d" % i: i for i in range(12)}
print(list(pairs(data))[:3])
gen = pairs(data)
print(next(gen), gen.send("x"), next(gen))
print(joined(data))
print(sum(enumerated(range(30))))
for _ in range(40):
    total = [joined(data) for _ in range(3)]
print(len(total[0]), list(enumerated([5, 6, 7])))
try:
    gen = pairs(data)
    next(gen)
    data["new"] = 1
    next(gen)
    next(gen)
except RuntimeError as error:
    print("RuntimeError", error)

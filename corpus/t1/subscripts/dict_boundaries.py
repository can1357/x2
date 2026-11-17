# tier: 1
# features: dicts, indexing, errors
# expect: stdout
d = {1: "int", 1.5: "float", (1, 2): "tuple", "": "empty", None: "none"}
print(d[1.0], d[True], d[(1, 2)], d[""], d[None])
for key in [2, (1, 2, 3), "x", False]:
    try:
        print(d[key])
    except KeyError as error:
        print("KeyError:", error, repr(error.args[0]))
for key in [[1], {}, {1}]:
    try:
        d[key] = 1
    except TypeError as error:
        print("TypeError:", error)
d[1] = "replaced"
print(d[True], list(d)[0])
try:
    del d["missing"]
except KeyError as error:
    print("KeyError:", error)
print(d.get([1], "x") if False else "skip", d.pop("nope", "dflt"))

# tier: 6
# features: json
# expect: stdout
import json

# Lists and tuples of numbers, None and bools, nested several deep, as the encoder writes
# runs of them: every separator, a non-finite float inside a run, containers that need the
# general path in the middle of a run, and cycles through nested lists.
values = [1.5, -0.0, 0, -7, 2**46, -(2**46), 2**62, True, False, None, 1e16, 5e-324, 1 / 3]
for separators in [(",", ":"), (", ", ": "), (" ,", ":"), (";", "="), ("\t", ":")]:
    print(json.dumps(values, separators=separators))
    print(json.dumps([[1.5, 2.5], (3, 4), [[None, [True]], []], [[[[[[1]]]]]]],
                     separators=separators))
print(json.dumps([[float(i), i] for i in range(12)]))
print(json.dumps([1, [2, "s", 3], (4, {"k": [5, 6]}), [7, 8.5]]))
print(json.dumps([[1, float("nan")], [float("inf"), -float("inf")]]))
for bad in [[1, [2, float("nan")]], [[float("inf")]]]:
    try:
        json.dumps(bad, allow_nan=False)
    except ValueError as error:
        print("ValueError", error)
print(json.dumps([[1, 2], [3]], indent=1))

class Big(int):
    pass

class Real(float):
    def __repr__(self):
        return "Real"

print(json.dumps([[1, Big(2), Real(2.5)], [Real(3.0), 4]]))

inner = [1, 2]
outer = [inner, [inner, 3]]
inner.append(outer)
try:
    json.dumps(outer)
except ValueError as error:
    print("ValueError", error)
loop = [[1.0]]
loop[0].append(loop)
try:
    json.dumps(loop)
except ValueError as error:
    print("ValueError", error)
deep = [1.5]
for _ in range(6):
    deep = [deep, [2]]
print(json.dumps(deep))
print(json.dumps(deep, check_circular=False))

calls = []

def default(value):
    calls.append(type(value).__name__)
    return [1.5, [None]]

print(json.dumps([[0.5, object()], [object(), [2]]], default=default), calls)

# tier: 3
# features: exceptions, messages, dicts
# expect: stdout
d = {"a": 1}
for key in ["b", 1, (1, 2), None, "", "with 'quote'"]:
    try:
        d[key]
    except KeyError as error:
        print("KeyError:", error, "|", repr(error))
try:
    {}.popitem()
except KeyError as error:
    print("KeyError:", error)
empty = set()
try:
    empty.remove(0)
except KeyError as error:
    print("KeyError:", error)
try:
    {1}.remove(2)
except KeyError as error:
    print("KeyError:", error)
import collections
try:
    collections.OrderedDict().popitem()
except KeyError as error:
    print("KeyError:", error)

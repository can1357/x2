# tier: 6
# features: py315, json, frozendict
# expect: stdout
# json in 3.15: frozendict serializes like dict; loads accepts array_hook.
import json
fd = frozendict(b=1, a=[1, frozendict(z=None)])
print(json.dumps(fd), json.dumps(fd, sort_keys=True))
print(json.dumps([fd, {"k": fd}], indent=1))
print(json.dumps(frozendict({1: 2, 2.5: 3, True: 4, None: 5})))
print(json.dumps(frozendict()), json.dumps({"x": frozendict()}, separators=(",", ":")))
text = '{"a": [1, [2, 3]], "b": {"c": []}}'
print(json.loads(text, array_hook=tuple))
print(json.loads(text, object_pairs_hook=frozendict, array_hook=tuple))
print(json.loads("[]", array_hook=len), json.loads("[[], [1]]", array_hook=len))
calls = []
def hook(values):
    calls.append(list(values))
    return values[::-1]
print(json.loads("[1, [2, 3], [[4]]]", array_hook=hook), calls)
print(json.JSONDecoder(array_hook=set).decode('[1, 1, 2]') == {1, 2})
decoder = json.JSONDecoder(array_hook=tuple, object_hook=lambda d: sorted(d))
print(decoder.array_hook, decoder.decode('{"b": [1], "a": 2}'))
print(json.load.__kwdefaults__, "array_hook" in json.loads.__code__.co_varnames)

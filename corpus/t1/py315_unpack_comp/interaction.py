# tier: 1
# features: py315, comprehensions, unpacking, list
# expect: stdout
# Starred comprehensions compose with ordinary unpacking and literals.
parts = [[1, 2], [3]]
print([0, *[*p for p in parts], 4])
a, *rest = [*p for p in parts]
print(a, rest)
print(*[*p for p in parts], sep=",")
print({"k": [*p for p in parts], **{**d for d in [{"z": 1}]}})
print((*[*p for p in parts],))
# As an argument to sorted with a key.
print(sorted([*w for w in ["ca", "b"]], key=str.upper))
# Inside f-strings.
print(f"{[*p for p in parts]!r} {len({*p for p in parts})}")
# Starred comprehension result used in a slice assignment.
target = [9, 9, 9, 9]
target[1:3] = [*p for p in parts]
print(target)
# Comparison and identity of fresh results.
print([*p for p in parts] == [*p for p in parts], [*p for p in parts] is [*p for p in parts])
# Inside a lambda default.
f = lambda xs=[*p for p in parts]: xs[::-1]
print(f())

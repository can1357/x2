# tier: 1
# features: builtins, sorted, min, max
# expect: stdout
words = ["bb", "a", "ccc", "dd", ""]
print(sorted(words, key=len), sorted(words, key=len, reverse=True))
print(min(words, key=len), max(words, key=len), min(words), max(words))
print(min([], default="empty"), max((), key=len, default=0), min(3, 1, 2), max("abc"))
for call in [lambda: min([]), lambda: max(), lambda: min(1), lambda: max([1, "a"]),
             lambda: sorted([1, None]), lambda: min([1], [2], default=0)]:
    try:
        print(call())
    except (TypeError, ValueError) as error:
        print(type(error).__name__ + ":", error)
print(sorted([(1, "b"), (1, "a"), (0, "z")]), max([float("nan"), 1]), min([1, float("nan")]))

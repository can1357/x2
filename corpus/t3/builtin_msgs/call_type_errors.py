# tier: 3
# features: exceptions, calls, messages
# expect: stdout
cases = [lambda: len(), lambda: len(1, 2), lambda: len(5), lambda: abs("a"), lambda: sum(["a"]),
         lambda: sum([1], "s"), lambda: isinstance(1, 2), lambda: issubclass(1, int), lambda: iter(1, 2),
         lambda: getattr(1), lambda: setattr(1, "x", 2), lambda: sorted(1), lambda: hasattr(1, 2),
         lambda: [].sort(key=1, reverse="x") or [2, 1].sort(key=1)]
for case in cases:
    try:
        case()
    except (TypeError, AttributeError) as error:
        print(type(error).__name__ + ":", error)

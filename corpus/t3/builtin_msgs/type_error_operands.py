# tier: 3
# features: exceptions, operators, messages
# expect: stdout
cases = [lambda: 1 + "a", lambda: "a" + 1, lambda: [] + (), lambda: 1 < "a", lambda: None > None,
         lambda: [1] * 1.5, lambda: "a" * "b", lambda: -"x", lambda: 1 @ 2, lambda: {} | [],
         lambda: 2 ** "x", lambda: divmod("a", 1), lambda: 1 << 1.0, lambda: ~[]]
for case in cases:
    try:
        case()
    except TypeError as error:
        print("TypeError:", error)
try:
    1 << -1
except ValueError as error:
    print("ValueError:", error)

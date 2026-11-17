# tier: 1
# features: formatting, percent
# expect: stdout
cases = [("%5.2f|%-6d|%+d", (3.14159, 42, 5)), ("%x %X %o %#x %#o", (255, 255, 8, 255, 8)),
         ("%c%c", (65, "z")), ("%r %a", ("é", "é")), ("%%", ()), ("%(a)s-%(b)d", {"a": "x", "b": 2}),
         ("%*d|%-*d|", (5, 1, 4, 2)), ("%.3s", ("abcdef",)), ("%e %g %G", (12345.678, 0.00001, 1e20)),
         ("%05d %05.1f % d", (-3, -2.5, 4)), ("%s", ((1, 2),)), ("%i %u", (3.9, -2))]
for fmt, args in cases:
    print(repr(fmt % args))
for fmt, args in [("%d", ("x",)), ("%s %s", (1,)), ("%s", (1, 2)), ("%z", (1,)), ("%c", (1114112,)),
                  ("%(a)s", (1,)), ("%d", (1.5j,)), ("%c", ("ab",))]:
    try:
        print(fmt % args)
    except (TypeError, ValueError, OverflowError, KeyError) as error:
        print(repr(fmt), type(error).__name__ + ":", error)

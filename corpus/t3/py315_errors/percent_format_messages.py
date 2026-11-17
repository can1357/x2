# tier: 3
# features: py315, builtin_msgs, formatting
# expect: stdout
# printf-style formatting errors use the 3.15 wording.
def attempt(fmt, value):
    try:
        print(repr(fmt % value))
    except (TypeError, ValueError, OverflowError) as exc:
        print(fmt, type(exc).__name__, exc)
for spec in ("%d", "%i", "%u", "%x", "%X", "%o", "%e", "%f", "%g", "%c"):
    attempt(spec, "text")
attempt("%d", None)
attempt("%x", 1.5)
attempt("%c", 1.5)
attempt("%c", "ab")
attempt("%c", -1)
attempt("%(k)d", {"k": "v"})
attempt("%*d", ("a", 1))
attempt("%.*f", ("a", 1.0))
attempt("%d %d", (1,))
attempt("%d", (1, 2))
attempt("%z", 1)
attempt(b"%d", b"x")
attempt(b"%c", 300)
attempt(b"%s", "str")

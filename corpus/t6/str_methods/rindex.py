# tier: 6
# features: str_methods, str, rindex
# expect: stdout
for s, sub, start, end in [("ababa", "aba", 0, 5), ("abc", "", 4, 5), ("abc", "", -1, 3), ("😀a😀", "😀", -2, 9), ("", "x", 0, 0)]:
    try:
        print(s.rindex(sub, start, end))
    except ValueError as e:
        print(type(e).__name__)

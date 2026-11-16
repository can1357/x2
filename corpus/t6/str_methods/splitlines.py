# tier: 6
# features: str_methods, str, splitlines
# expect: stdout
for s in ["", "a\r\nb\rc\nd\vE\fF\x85G\u2028H\u2029", "\n", "a\n"]:
    print(s.splitlines(), s.splitlines(True))

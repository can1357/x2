# tier: 1
# features: strings, str
# expect: stdout
print("a\r\nb\rc\nd\v\u2028e\n".splitlines())
print("a\r\nb\n".splitlines(True), "".splitlines())

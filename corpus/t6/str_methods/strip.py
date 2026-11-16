# tier: 6
# features: str_methods, str, strip
# expect: stdout
print("abbaXba".strip("ab"))
print("\u2003 x \t".strip())
print("abc".strip(""))

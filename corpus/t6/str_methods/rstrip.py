# tier: 6
# features: str_methods, str, rstrip
# expect: stdout
print("abbaXba".rstrip("ab"))
print("\u2003 x \t".rstrip())
print("abc".rstrip(""))

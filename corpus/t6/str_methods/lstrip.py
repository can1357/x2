# tier: 6
# features: str_methods, str, lstrip
# expect: stdout
print("abbaXba".lstrip("ab"))
print("\u2003 x \t".lstrip())
print("abc".lstrip(""))

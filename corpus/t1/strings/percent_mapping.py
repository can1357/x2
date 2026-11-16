# tier: 1
# features: strings, str, format
# expect: stdout
print("%(x)s:%(n)04d:%(x)r" % {"x": "é", "n": 7})
print("%*.*f" % (8, 2, 1.25))

# tier: 5
# features: tstrings, pep750
# expect: stdout
x = 2
template = t"a" t"{x}" t"b"
print(template.strings, template.values)

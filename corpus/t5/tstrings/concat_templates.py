# tier: 5
# features: tstrings, pep750
# expect: stdout
a, b = 1, 2
template = t"A{a}" + t"B{b}C"
print(template.strings, template.values)

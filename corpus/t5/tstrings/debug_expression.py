# tier: 5
# features: tstrings, pep750
# expect: stdout
x = 4
template = t"{x = }"
print(template.strings)
i = template.interpolations[0]
print(i.expression, i.conversion, i.value)

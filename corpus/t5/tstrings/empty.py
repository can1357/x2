# tier: 5
# features: tstrings, pep750
# expect: stdout
template = t""
print(template.strings, template.interpolations, template.values)
print(list(template))

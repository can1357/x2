# tier: 5
# features: tstrings, pep750
# expect: stdout
x = 3
template = t"a{x}b"
print(type(template).__name__)
print(template.strings, template.values)
for i in template.interpolations:
 print(i.value, i.expression, i.conversion, i.format_spec)

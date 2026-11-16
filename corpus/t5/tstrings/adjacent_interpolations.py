# tier: 5
# features: tstrings, pep750
# expect: stdout
a, b = 1, 2
template = t"{a}{b}"
print(template.strings, template.values)
for part in template:
 print(type(part).__name__, part.value if hasattr(part, 'value') else part)

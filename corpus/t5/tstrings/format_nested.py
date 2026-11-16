# tier: 5
# features: tstrings, pep750
# expect: stdout
value, width, precision = 1.25, 7, 1
template = t"{value:{width}.{precision}f}"
i = template.interpolations[0]
print(i.value, i.expression, i.format_spec)
print(template.values)

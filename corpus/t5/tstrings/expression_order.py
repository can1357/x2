# tier: 5
# features: tstrings, pep750
# expect: stdout
def value(x):
 print('evaluate', x)
 return x
template = t"{value(1)}{value(2):{value(3)}}"
print(template.values)
print([i.format_spec for i in template.interpolations])

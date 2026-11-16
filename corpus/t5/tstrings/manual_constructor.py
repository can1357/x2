# tier: 5
# features: tstrings, pep750
# expect: stdout
from string.templatelib import Template, Interpolation
i = Interpolation(5, 'five', None, '03d')
template = Template('a', 'b', i, 'c')
print(template.strings, template.values)
print(i.expression, i.conversion, i.format_spec)

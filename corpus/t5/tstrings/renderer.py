# tier: 5
# features: tstrings, pep750
# expect: stdout
from string.templatelib import Interpolation, convert
def render(template):
 parts = []
 for part in template:
  if isinstance(part, Interpolation):
   value = convert(part.value, part.conversion)
   parts.append(format(value, part.format_spec))
  else: parts.append(part)
 return ''.join(parts)
x, word = 3.5, 'é'
print(render(t"value={x:06.2f}, word={word!r}"))

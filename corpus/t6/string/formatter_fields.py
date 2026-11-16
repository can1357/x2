# tier: 6
# features: string
# expect: stdout
from string import Formatter
f = Formatter()
print(f.format('{0[x]}:{name!r:>5}', {'x': 7}, name='é'))
print(f.vformat('{}-{}', (1, 2), {}))
print(list(f.parse('a{{b}}{x!s:03}')))

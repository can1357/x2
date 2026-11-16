# tier: 3
# features: groups
# expect: stdout
a = ValueError('a')
g = ExceptionGroup('g', [a, TypeError('b')])
d = g.derive([a])
print(type(d).__name__, d.message, len(d.exceptions), d.exceptions[0] is a)

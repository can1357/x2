# tier: 3
# features: groups
# expect: stdout
a = ValueError('a')
g = ExceptionGroup('g', [a, TypeError('b')])
s = g.subgroup(ValueError)
print(s.message, len(s.exceptions), s.exceptions[0] is a)
print(g.subgroup(KeyError))
print(g.subgroup(Exception) is g)

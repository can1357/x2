# tier: 3
# features: groups
# expect: stdout
a = ValueError('a')
b = TypeError('b')
g = ExceptionGroup('group', [a, b])
print(g.message, type(g.exceptions).__name__, len(g.exceptions))
print(g.exceptions[0] is a, g.exceptions[1] is b)
print(str(g), g.args)

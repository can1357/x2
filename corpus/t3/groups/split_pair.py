# tier: 3
# features: groups
# expect: stdout
g = ExceptionGroup('g', [ValueError('a'), TypeError('b'), ValueError('c')])
yes, no = g.split(ValueError)
print([type(e).__name__ for e in yes.exceptions])
print([type(e).__name__ for e in no.exceptions])
print(g.split(Exception)[1], g.split(KeyError)[0])

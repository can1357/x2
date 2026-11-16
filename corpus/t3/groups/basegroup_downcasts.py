# tier: 3
# features: groups
# expect: stdout
g = BaseExceptionGroup('g', [ValueError('a')])
print(type(g).__name__)
b = BaseExceptionGroup('b', [KeyboardInterrupt(), ValueError()])
print(type(b).__name__)
yes, no = b.split(Exception)
print(type(yes).__name__, type(no).__name__)

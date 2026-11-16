# tier: 2
# features: dunders
# expect: stdout
class C:
    def __format__(self, spec): return 'spec=' + spec
c = C(); print(format(c), format(c, '>8'), f'{c:xyz}')

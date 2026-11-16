# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
import __main__
item: Later
print('declared')
class Later: pass
print(__main__.__annotations__['item'] is Later)

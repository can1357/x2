# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
import __main__
def mark():
 print('module annotation')
 return int
x: mark()
print('declared')
print(__main__.__annotations__['x'] is int)
print(__main__.__annotations__['x'] is int)

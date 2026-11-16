# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
def mark():
 print('annotation')
 return int
def f(x: mark()): pass
print('defined')
print(f.__annotations__)
print(f.__annotations__)

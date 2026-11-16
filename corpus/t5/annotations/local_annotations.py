# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
def f():
 x: missing_name()
 print('body')
 return 3
print(f())
print(f.__annotations__)

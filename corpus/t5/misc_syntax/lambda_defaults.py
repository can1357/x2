# tier: 5
# features: misc_syntax, syntax
# expect: stdout
def mark(x):
 print('default', x)
 return x
f = lambda a=mark(3), /, *, b=4: (a, b)
print(f(), f(8, b=9))

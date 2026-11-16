# tier: 5
# features: walrus, assignment_expression
# expect: stdout
def f():
 x = 'before'
 g = ((x := i) for i in range(2))
 print(x)
 print(next(g), x)
 print(next(g), x)
f()

# tier: 5
# features: walrus, assignment_expression
# expect: stdout
def f():
 result = [y for x in [-1, 0, 2] if (y := x * 3) > 0]
 print(result, y)
f()

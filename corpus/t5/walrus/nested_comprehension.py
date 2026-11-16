# tier: 5
# features: walrus, assignment_expression
# expect: stdout
def f():
 values = [[(last := (i, j)) for j in range(2)] for i in range(2)]
 print(values, last)
f()

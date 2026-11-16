# tier: 5
# features: walrus, assignment_expression
# expect: stdout
def f(*args): print(args)
f((x := 3), x + 1, (x := 8), x)
print(x)

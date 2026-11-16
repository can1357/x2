# tier: 5
# features: walrus, assignment_expression
# expect: stdout
print((x := 1 < 2), type(x).__name__)
print((x := 1) < 2, type(x).__name__)

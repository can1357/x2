# tier: 5
# features: walrus, assignment_expression
# expect: stdout
x = 'old'
print(False and (x := 1), x)
print(True or (x := 2), x)
print((x := []) or (x := [3]), x)

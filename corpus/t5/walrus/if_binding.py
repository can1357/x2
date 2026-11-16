# tier: 5
# features: walrus, assignment_expression
# expect: stdout
if (n := 0): print('bad')
else: print(n)
if (n := 2**70): print(n)

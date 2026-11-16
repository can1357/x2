# tier: 5
# features: walrus, assignment_expression
# expect: stdout
def f():
 d = {(key := x + 1): key * 10 for x in range(3)}
 print(d, key)
f()

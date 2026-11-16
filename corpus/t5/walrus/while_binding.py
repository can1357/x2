# tier: 5
# features: walrus, assignment_expression
# expect: stdout
values = iter([3, 2, 0, 9])
while (n := next(values)):
 print(n)
print('end', n, next(values))

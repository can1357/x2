# tier: 5
# features: walrus, assignment_expression
# expect: stdout
def f():
 result = [(last := x * 2) for x in range(3)]
 print(result, last)
 try: print(x)
 except NameError as e: print(type(e).__name__)
f()
